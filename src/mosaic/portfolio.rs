//! Mosaic portfolio state and daily execution accounting.

use polars::prelude::*;

fn ensure_finite(
    value: f64,
    day_index: usize,
    asset_index: Option<usize>,
    stage: &'static str,
    reason: &'static str,
    field: &'static str,
) -> PolarsResult<f64> {
    if value.is_finite() {
        return Ok(value);
    }
    bail_non_finite(value, day_index, asset_index, stage, reason, field)
}

#[cold]
#[inline(never)]
fn bail_non_finite(
    value: f64,
    day_index: usize,
    asset_index: Option<usize>,
    stage: &'static str,
    reason: &'static str,
    field: &'static str,
) -> PolarsResult<f64> {
    let asset = asset_index
        .map(|index| format!(" asset_index={index}"))
        .unwrap_or_default();
    polars_bail!(ComputeError:
        "polars-bt mosaic failed: day_index={day_index}{asset} stage={stage} reason={reason} {field}={value}"
    )
}

/// Borrowed daily columns used to filter executable orders.
pub struct ExecutionInputs<'a> {
    /// Target weights for the day.
    pub weights: &'a [f64],
    /// Buy eligibility flags.
    pub buyable: &'a [bool],
    /// Sell eligibility flags.
    pub sellable: &'a [bool],
    /// Previous closes used as positive-price eligibility gates.
    pub prev_close: &'a [f64],
    /// VWAP values used as positive-price eligibility gates.
    pub vwap: &'a [f64],
}

/// Mutable Mosaic portfolio state.
///
/// Holdings are indexed by asset row position; all methods preserve the
/// original asset-order execution and error precedence.
#[derive(Debug, Clone)]
pub struct PortfolioState {
    hold: Vec<f64>,
    cash: f64,
    // Cached from `hold` and updated in every loop that mutates it.
    holdings_total: f64,
    // Cached count of holdings above the active-position threshold.
    holding_count: i64,
    daily_trade_abs: f64,
    daily_turnover: f64,
}

impl PortfolioState {
    /// Create a fully cash portfolio with `asset_num` zero holdings.
    pub fn new(asset_num: usize) -> Self {
        Self {
            hold: vec![0.0; asset_num],
            cash: 1.0,
            holdings_total: 0.0,
            holding_count: 0,
            daily_trade_abs: 0.0,
            daily_turnover: 0.0,
        }
    }

    /// Reset per-day trade and turnover accumulators.
    pub fn begin_day(&mut self) {
        self.daily_trade_abs = 0.0;
        self.daily_turnover = 0.0;
    }

    /// Apply one return vector to holdings and refresh cached aggregates.
    ///
    /// NaN returns are treated as zero return; non-finite holdings are errors.
    pub fn apply_returns(
        &mut self,
        returns: &[f64],
        day_index: usize,
        stage: &'static str,
    ) -> PolarsResult<()> {
        let mut total = 0.0;
        let mut count = 0_i64;
        for (asset_index, (holding, value)) in self.hold.iter_mut().zip(returns).enumerate() {
            let clean = if value.is_nan() { 0.0 } else { *value };
            let updated = ensure_finite(
                *holding * (1.0 + clean),
                day_index,
                Some(asset_index),
                stage,
                "NONFINITE_HOLDING",
                "holding",
            )?;
            *holding = updated;
            total += updated;
            if updated.abs() > 1e-8 {
                count += 1;
            }
        }
        self.holdings_total = total;
        self.holding_count = count;
        Ok(())
    }

    /// Write executable sell amounts using current NAV and sell constraints.
    pub fn sell_executed_into(
        &self,
        inputs: &ExecutionInputs<'_>,
        out: &mut [f64],
        day_index: usize,
    ) -> PolarsResult<()> {
        let nav = self.nav();
        for (asset_index, ((((&weight, holding), &sellable), &prev_close), &vwap)) in inputs
            .weights
            .iter()
            .zip(&self.hold)
            .zip(inputs.sellable)
            .zip(inputs.prev_close)
            .zip(inputs.vwap)
            .enumerate()
        {
            let clean = if weight.is_nan() { 0.0 } else { weight };
            let amount = ensure_finite(
                nav * clean - holding,
                day_index,
                Some(asset_index),
                "sell_target",
                "NONFINITE_TARGET_DIFFERENCE",
                "difference",
            )?;
            out[asset_index] = if amount < 0.0 && sellable && prev_close > 0.0 && vwap > 0.0 {
                amount
            } else {
                0.0
            };
        }
        Ok(())
    }

    /// Write executable buy amounts using remaining cash in asset order.
    ///
    /// Whole orders are filled if cash covers amount plus fee within the
    /// lofi-compatible relative tolerance; rejected orders leave cash available.
    pub fn buy_executed_into(
        &self,
        inputs: &ExecutionInputs<'_>,
        lg_fee: f64,
        out: &mut [f64],
        day_index: usize,
    ) -> PolarsResult<()> {
        let nav = self.nav();
        let mut remaining_cash = self.cash();
        for (asset_index, ((((&weight, holding), &buyable), &prev_close), &vwap)) in inputs
            .weights
            .iter()
            .zip(&self.hold)
            .zip(inputs.buyable)
            .zip(inputs.prev_close)
            .zip(inputs.vwap)
            .enumerate()
        {
            let clean = if weight.is_nan() { 0.0 } else { weight };
            let amount = ensure_finite(
                nav * clean - holding,
                day_index,
                Some(asset_index),
                "buy_target",
                "NONFINITE_TARGET_DIFFERENCE",
                "difference",
            )?;
            let eligible = amount > 0.0 && buyable && prev_close > 0.0 && vwap > 0.0;
            if !eligible {
                out[asset_index] = 0.0;
                continue;
            }
            let required_cash = amount * (1.0 + lg_fee);
            // Match lofi's relative tolerance for roundoff at the cash boundary.
            out[asset_index] = if required_cash <= remaining_cash
                || (required_cash.is_finite()
                    && required_cash - remaining_cash <= 1e-12 * required_cash)
            {
                remaining_cash -= required_cash;
                amount
            } else {
                0.0
            };
        }
        Ok(())
    }

    /// Apply signed deal amounts, update cash/fees, and refresh cached totals.
    pub fn apply_deals(
        &mut self,
        amounts: &[f64],
        fee_rate: f64,
        day_index: usize,
        stage: &'static str,
    ) -> PolarsResult<()> {
        // Accumulate totals while updating holdings; report holding errors
        // after trade-total checks to preserve the original error precedence.
        let mut traded_abs = 0.0;
        let mut traded_net = 0.0;
        let mut total = 0.0;
        let mut count = 0_i64;
        let mut bad_holding = None;
        for (asset_index, (holding, &amount)) in self.hold.iter_mut().zip(amounts).enumerate() {
            let updated = *holding + amount;
            traded_abs += amount.abs();
            traded_net += amount;
            *holding = updated;
            total += updated;
            if updated.abs() > 1e-8 {
                count += 1;
            }
            if bad_holding.is_none() && !updated.is_finite() {
                bad_holding = Some((asset_index, updated));
            }
        }
        let traded_abs = ensure_finite(
            traded_abs,
            day_index,
            None,
            stage,
            "NONFINITE_TRADE_TOTAL",
            "traded_abs",
        )?;
        let traded_net = ensure_finite(
            traded_net,
            day_index,
            None,
            stage,
            "NONFINITE_TRADE_TOTAL",
            "traded_net",
        )?;
        self.daily_trade_abs = ensure_finite(
            self.daily_trade_abs + traded_abs,
            day_index,
            None,
            stage,
            "NONFINITE_TURNOVER_BASE",
            "daily_trade_abs",
        )?;
        if let Some((asset_index, value)) = bad_holding {
            ensure_finite(
                value,
                day_index,
                Some(asset_index),
                stage,
                "NONFINITE_HOLDING",
                "holding",
            )?;
        }
        self.holdings_total = total;
        self.holding_count = count;
        self.cash = ensure_finite(
            self.cash - traded_net - traded_abs * fee_rate,
            day_index,
            None,
            stage,
            "NONFINITE_CASH",
            "cash",
        )?;
        Ok(())
    }

    /// Finalize daily turnover as `daily_trade_abs / nav`, or zero for tiny NAV.
    pub fn finalize_turnover(&mut self, day_index: usize) -> PolarsResult<()> {
        let nav = ensure_finite(
            self.nav(),
            day_index,
            None,
            "snapshot",
            "NONFINITE_NAV",
            "nav",
        )?;
        self.daily_turnover = if nav > 1e-12 {
            ensure_finite(
                self.daily_trade_abs / nav,
                day_index,
                None,
                "snapshot",
                "NONFINITE_TURNOVER",
                "turnover",
            )?
        } else {
            0.0
        };
        Ok(())
    }

    /// Return cash plus cached holdings value.
    pub fn nav(&self) -> f64 {
        self.cash + self.holdings_total
    }

    /// Return current cash balance.
    pub fn cash(&self) -> f64 {
        self.cash
    }

    /// Return the most recently finalized daily turnover.
    pub fn turnover(&self) -> f64 {
        self.daily_turnover
    }

    /// Return the raw holdings vector for tests.
    #[cfg(test)]
    pub fn holdings(&self) -> &[f64] {
        &self.hold
    }

    /// Return the cached count of holdings above the active-position threshold.
    pub fn holding_count(&self) -> i64 {
        self.holding_count
    }
}

#[cfg(test)]
mod tests {
    use super::{ExecutionInputs, PortfolioState};

    #[test]
    fn applies_returns_and_deals() {
        let mut state = PortfolioState::new(2);
        state.apply_deals(&[0.4, 0.6], 0.0001, 0, "test").unwrap();
        state.apply_returns(&[0.10, -0.10], 0, "test").unwrap();
        assert!((state.cash() + 0.0001).abs() < 1e-15);
        assert!((state.holdings()[0] - 0.44).abs() < 1e-15);
        assert!((state.holdings()[1] - 0.54).abs() < 1e-15);
        assert!((state.nav() - 0.9799).abs() < 1e-15);
    }

    #[test]
    fn executed_uses_nav_after_initial_build() {
        let mut state = PortfolioState::new(2);
        let mut out = [0.0; 2];
        let weights = [0.4, 0.6];
        let mut inputs = ExecutionInputs {
            weights: &weights,
            buyable: &[true; 2],
            sellable: &[true; 2],
            prev_close: &[10.0; 2],
            vwap: &[10.0; 2],
        };
        state.buy_executed_into(&inputs, 0.0, &mut out, 0).unwrap();
        assert_eq!(out, [0.4, 0.6]);
        state.apply_deals(&[0.4, 0.6], 0.0, 0, "test").unwrap();
        state.apply_returns(&[0.10, -0.10], 0, "test").unwrap();
        let weights = [0.5, 0.5];
        inputs.weights = &weights;
        state.sell_executed_into(&inputs, &mut out, 0).unwrap();
        assert_eq!(out[0], 0.0);
        assert!((out[1] - (-0.05)).abs() < 1e-15);
        state.apply_deals(&[0.0, -0.05], 0.0, 0, "test").unwrap();
        state.buy_executed_into(&inputs, 0.0, &mut out, 0).unwrap();
        assert!((out[0] - 0.05).abs() < 1e-15);
        assert_eq!(out[1], 0.0);
    }
}

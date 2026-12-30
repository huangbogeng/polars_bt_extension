//! Tempo portfolio state with separate total and T+1-sellable holdings.

use polars::prelude::*;

fn ensure_finite(
    value: f64,
    time_index: usize,
    asset_index: Option<usize>,
    stage: &'static str,
    field: &'static str,
) -> PolarsResult<f64> {
    if value.is_finite() {
        return Ok(value);
    }
    bail_non_finite(value, time_index, asset_index, stage, field)
}

#[cold]
#[inline(never)]
fn bail_non_finite(
    value: f64,
    time_index: usize,
    asset_index: Option<usize>,
    stage: &'static str,
    field: &'static str,
) -> PolarsResult<f64> {
    let asset = asset_index
        .map(|index| format!(" asset_index={index}"))
        .unwrap_or_default();
    polars_bail!(
        ComputeError:
        "polars-bt tempo failed: time_index={time_index}{asset} stage={stage} \
         reason=NONFINITE_STATE {field}={value}"
    )
}

/// Mutable Tempo portfolio state.
///
/// `hold` tracks total exposure and `sellable_hold` tracks what may be sold
/// under T+1; cached aggregate fields stay in sync with `hold`.
#[derive(Debug, Clone)]
pub struct PortfolioState {
    hold: Vec<f64>,
    sellable_hold: Vec<f64>,
    cash: f64,
    // Cached from `hold` and updated in every loop that mutates it.
    holdings_total: f64,
    // Cached count of holdings above the active-position threshold.
    holding_count: i64,
}

impl PortfolioState {
    /// Create a fully cash portfolio with `asset_num` zero holdings.
    pub fn new(asset_num: usize) -> Self {
        Self {
            hold: vec![0.0; asset_num],
            sellable_hold: vec![0.0; asset_num],
            cash: 1.0,
            holdings_total: 0.0,
            holding_count: 0,
        }
    }

    /// Make all current holdings sellable at a new trade date.
    pub fn release_t1(&mut self) {
        self.sellable_hold.clone_from(&self.hold);
    }

    /// Mark both holding vectors with the period return and refresh aggregates.
    ///
    /// NaN returns are treated as zero return; infinite clean returns or
    /// non-finite resulting state are errors.
    pub fn apply_returns(&mut self, returns: &[f64], time_index: usize) -> PolarsResult<()> {
        let mut total = 0.0;
        let mut count = 0_i64;
        for (asset_index, ((holding, sellable), value)) in self
            .hold
            .iter_mut()
            .zip(self.sellable_hold.iter_mut())
            .zip(returns)
            .enumerate()
        {
            let clean = if value.is_nan() { 0.0 } else { *value };
            polars_ensure!(
                clean.is_finite(),
                ComputeError:
                "polars-bt tempo failed: time_index={time_index} asset_index={asset_index} \
                 stage=mark reason=NONFINITE_RETURN period_ret={value}"
            );
            let factor = 1.0 + clean;
            let updated = ensure_finite(
                *holding * factor,
                time_index,
                Some(asset_index),
                "mark",
                "holding",
            )?;
            *holding = updated;
            *sellable = ensure_finite(
                *sellable * factor,
                time_index,
                Some(asset_index),
                "mark",
                "sellable_holding",
            )?;
            total += updated;
            if updated.abs() > 1e-8 {
                count += 1;
            }
        }
        self.holdings_total = total;
        self.holding_count = count;
        Ok(())
    }

    /// Write executable sell amounts, capped by currently sellable holdings.
    pub fn sell_executed_into(
        &self,
        weights: &[f64],
        sellable: &[bool],
        out: &mut [f64],
        time_index: usize,
    ) -> PolarsResult<()> {
        let nav = ensure_finite(self.nav(), time_index, None, "target", "nav")?;
        for (asset_index, (((weight, holding), &sellable), slot)) in weights
            .iter()
            .zip(&self.hold)
            .zip(sellable)
            .zip(out.iter_mut())
            .enumerate()
        {
            let clean = if weight.is_nan() { 0.0 } else { *weight };
            let amount = ensure_finite(
                nav * clean - holding,
                time_index,
                Some(asset_index),
                "target",
                "difference",
            )?;
            *slot = if amount < 0.0 && sellable {
                amount.max(-self.sellable(asset_index))
            } else {
                0.0
            };
        }
        Ok(())
    }

    /// Write executable buy amounts under the strict cumulative cash limit.
    pub fn buy_executed_into(
        &self,
        weights: &[f64],
        buyable: &[bool],
        lg_fee: f64,
        out: &mut [f64],
        time_index: usize,
    ) -> PolarsResult<()> {
        let nav = ensure_finite(self.nav(), time_index, None, "target", "nav")?;
        let available_cash = self.cash();
        let mut cumulative = 0.0;
        for (asset_index, (((weight, holding), &buyable), slot)) in weights
            .iter()
            .zip(&self.hold)
            .zip(buyable)
            .zip(out.iter_mut())
            .enumerate()
        {
            let clean = if weight.is_nan() { 0.0 } else { *weight };
            let amount = ensure_finite(
                nav * clean - holding,
                time_index,
                Some(asset_index),
                "target",
                "difference",
            )?;
            let eligible = amount > 0.0 && buyable;
            let candidate = if eligible { amount } else { 0.0 };
            cumulative += candidate * (1.0 + lg_fee);
            *slot = if eligible && cumulative < available_cash {
                amount
            } else {
                0.0
            };
        }
        Ok(())
    }

    /// Return non-negative sellable quantity for one asset index.
    pub fn sellable(&self, asset_index: usize) -> f64 {
        self.sellable_hold[asset_index].max(0.0)
    }

    /// Apply signed sell amounts and return absolute sell turnover.
    pub fn apply_sells(
        &mut self,
        amounts: &[f64],
        fee_rate: f64,
        time_index: usize,
    ) -> PolarsResult<f64> {
        let mut traded_abs = 0.0;
        let mut traded_net = 0.0;
        let mut total = 0.0;
        let mut count = 0_i64;
        for (asset_index, ((holding, sellable), amount)) in self
            .hold
            .iter_mut()
            .zip(self.sellable_hold.iter_mut())
            .zip(amounts)
            .enumerate()
        {
            traded_abs += amount.abs();
            traded_net += amount;
            let updated = ensure_finite(
                *holding + amount,
                time_index,
                Some(asset_index),
                "sell",
                "holding",
            )?;
            *holding = updated;
            *sellable = ensure_finite(
                *sellable + amount,
                time_index,
                Some(asset_index),
                "sell",
                "sellable_holding",
            )?;
            total += updated;
            if updated.abs() > 1e-8 {
                count += 1;
            }
        }
        self.holdings_total = total;
        self.holding_count = count;
        self.cash = ensure_finite(
            self.cash - traded_net - traded_abs * fee_rate,
            time_index,
            None,
            "sell",
            "cash",
        )?;
        Ok(traded_abs)
    }

    /// Apply positive buy amounts and return buy turnover.
    ///
    /// `t1 = true` leaves purchased quantity non-sellable until the next date.
    pub fn apply_buys(
        &mut self,
        amounts: &[f64],
        fee_rate: f64,
        t1: bool,
        time_index: usize,
    ) -> PolarsResult<f64> {
        let mut traded_abs = 0.0;
        let mut total = 0.0;
        let mut count = 0_i64;
        for (asset_index, ((holding, sellable), amount)) in self
            .hold
            .iter_mut()
            .zip(self.sellable_hold.iter_mut())
            .zip(amounts)
            .enumerate()
        {
            traded_abs += amount;
            let updated = ensure_finite(
                *holding + amount,
                time_index,
                Some(asset_index),
                "buy",
                "holding",
            )?;
            *holding = updated;
            if !t1 {
                *sellable = ensure_finite(
                    *sellable + amount,
                    time_index,
                    Some(asset_index),
                    "buy",
                    "sellable_holding",
                )?;
            }
            total += updated;
            if updated.abs() > 1e-8 {
                count += 1;
            }
        }
        self.holdings_total = total;
        self.holding_count = count;
        self.cash = ensure_finite(
            self.cash - traded_abs * (1.0 + fee_rate),
            time_index,
            None,
            "buy",
            "cash",
        )?;
        Ok(traded_abs)
    }

    /// Return current cash balance.
    pub fn cash(&self) -> f64 {
        self.cash
    }

    /// Return cash plus cached holdings value.
    pub fn nav(&self) -> f64 {
        self.cash + self.holdings_total
    }

    /// Return the cached count of holdings above the active-position threshold.
    pub fn holding_count(&self) -> i64 {
        self.holding_count
    }
}

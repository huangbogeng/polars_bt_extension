//! Daily Mosaic state-machine driver.

use polars::prelude::*;

use super::portfolio::{ExecutionInputs, PortfolioState};

/// Borrowed columns for one date block, all of length `asset_num`.
pub struct DailySlice<'a> {
    /// Target weights for the day.
    pub weight: &'a [f64],
    /// Overnight returns applied before the rebalance.
    pub ovn_ret: &'a [f64],
    /// Intraday returns applied after the rebalance.
    pub ind_ret: &'a [f64],
    /// Whether buys are allowed per asset.
    pub buyable: &'a [bool],
    /// Whether sells are allowed per asset.
    pub sellable: &'a [bool],
    /// Previous closes used as positive-price eligibility gates.
    pub prev_close: &'a [f64],
    /// VWAP values used as positive-price eligibility gates.
    pub vwap: &'a [f64],
    /// Per-asset rebalance flags; any `true` triggers rebalancing.
    pub is_rebalance: &'a [bool],
}

/// Validated engine-wide Mosaic configuration.
#[derive(Clone, Copy)]
pub struct Config {
    /// Number of assets in each day block.
    pub asset_num: usize,
    /// Sell fee rate applied to absolute sell turnover.
    pub st_fee: f64,
    /// Buy fee rate applied to buy turnover.
    pub lg_fee: f64,
}

impl Config {
    /// Create a Mosaic configuration from validated wrapper kwargs.
    pub fn new(asset_num: usize, st_fee: f64, lg_fee: f64) -> Self {
        Self {
            asset_num,
            st_fee,
            lg_fee,
        }
    }
}

/// Snapshot recorded at the end of one completed day.
#[derive(Debug, Clone, Copy)]
pub struct DailySnapshot {
    /// Remaining cash after all trades and fees.
    pub cash: f64,
    /// Cash plus marked holdings.
    pub nav: f64,
    /// Daily turnover relative to closing NAV.
    pub turnover: f64,
    /// Number of holdings above the active-position threshold.
    pub holding_count: i64,
}

/// Negative-cash stop recorded after the final snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Halt {
    /// Day index where the stop triggered.
    pub day_index: usize,
    /// Cash value that breached the stop threshold.
    pub cash: f64,
}

/// Result of running the Mosaic engine over a panel.
#[derive(Debug)]
pub struct RunOutcome {
    /// Snapshots for completed days.
    pub snapshots: Vec<DailySnapshot>,
    /// Set when negative cash truncated the run.
    pub halt: Option<Halt>,
}

fn validate_day(day: &DailySlice<'_>, asset_num: usize) -> PolarsResult<()> {
    let lengths = [
        day.weight.len(),
        day.ovn_ret.len(),
        day.ind_ret.len(),
        day.buyable.len(),
        day.sellable.len(),
        day.prev_close.len(),
        day.vwap.len(),
        day.is_rebalance.len(),
    ];
    if lengths.iter().any(|length| *length != asset_num) {
        polars_bail!(ShapeMismatch: "every daily slice must contain exactly {asset_num} assets");
    }
    Ok(())
}

/// Run the Mosaic state machine over date-ordered slices.
///
/// Each day applies overnight returns, optionally sells then buys toward
/// target weights, marks intraday returns, and records a snapshot. A negative
/// cash stop preserves that day's snapshot and truncates later days.
pub fn run_slices(days: &[DailySlice<'_>], config: Config) -> PolarsResult<RunOutcome> {
    let mut state = PortfolioState::new(config.asset_num);
    let mut snapshots = Vec::with_capacity(days.len());
    let mut halt = None;
    let mut executed = vec![0.0; config.asset_num];

    for (day_index, day) in days.iter().enumerate() {
        validate_day(day, config.asset_num)?;
        state.apply_returns(day.ovn_ret, day_index, "overnight_settlement")?;
        state.begin_day();

        if day.is_rebalance.iter().any(|value| *value) {
            let inputs = ExecutionInputs {
                weights: day.weight,
                buyable: day.buyable,
                sellable: day.sellable,
                prev_close: day.prev_close,
                vwap: day.vwap,
            };
            state.sell_executed_into(&inputs, &mut executed, day_index)?;
            state.apply_deals(&executed, config.st_fee, day_index, "sell_execution")?;

            state.buy_executed_into(&inputs, config.lg_fee, &mut executed, day_index)?;
            state.apply_deals(&executed, config.lg_fee, day_index, "buy_execution")?;
        }

        state.apply_returns(day.ind_ret, day_index, "intraday_settlement")?;
        state.finalize_turnover(day_index)?;
        snapshots.push(DailySnapshot {
            cash: state.cash(),
            nav: state.nav(),
            turnover: state.turnover(),
            holding_count: state.holding_count(),
        });

        if state.cash() < -0.00001 {
            halt = Some(Halt {
                day_index,
                cash: state.cash(),
            });
            break;
        }
    }

    Ok(RunOutcome { snapshots, halt })
}

#[cfg(test)]
mod tests {
    use super::{run_slices, Config, DailySlice};

    #[test]
    fn runs_sell_before_buy_and_preserves_row_order() {
        let days = vec![
            DailySlice {
                weight: &[0.7, 0.2],
                ovn_ret: &[0.0, 0.0],
                ind_ret: &[0.0, 0.0],
                buyable: &[true, true],
                sellable: &[true, true],
                prev_close: &[10.0, 10.0],
                vwap: &[10.0, 10.0],
                is_rebalance: &[true, true],
            },
            DailySlice {
                weight: &[0.0, 0.5],
                ovn_ret: &[0.0, 0.0],
                ind_ret: &[0.0, 0.0],
                buyable: &[true, true],
                sellable: &[true, true],
                prev_close: &[10.0, 10.0],
                vwap: &[10.0, 10.0],
                is_rebalance: &[true, true],
            },
        ];

        let snapshots = run_slices(&days, Config::new(2, 0.0, 0.0))
            .unwrap()
            .snapshots;

        assert_eq!(snapshots.len(), 2);
        assert!((snapshots[0].nav - 1.0).abs() < 1e-15);
        assert!((snapshots[1].turnover - 1.0).abs() < 1e-15);
        assert_eq!(snapshots[1].holding_count, 1);
    }

    #[test]
    fn skips_trading_when_rebalance_is_false() {
        let days = [DailySlice {
            weight: &[0.4, 0.4],
            ovn_ret: &[0.0, 0.0],
            ind_ret: &[0.0, 0.0],
            buyable: &[true, true],
            sellable: &[true, true],
            prev_close: &[10.0, 10.0],
            vwap: &[10.0, 10.0],
            is_rebalance: &[false, false],
        }];

        let snapshots = run_slices(&days, Config::new(2, 0.0, 0.0))
            .unwrap()
            .snapshots;

        assert_eq!(snapshots[0].turnover, 0.0);
        assert_eq!(snapshots[0].holding_count, 0);
    }

    #[test]
    fn unsellable_asset_is_retained() {
        let days = vec![
            DailySlice {
                weight: &[0.4, 0.0],
                ovn_ret: &[0.0, 0.0],
                ind_ret: &[0.0, 0.0],
                buyable: &[true, true],
                sellable: &[true, true],
                prev_close: &[10.0, 10.0],
                vwap: &[10.0, 10.0],
                is_rebalance: &[true, true],
            },
            DailySlice {
                weight: &[0.0, 0.4],
                ovn_ret: &[0.0, 0.0],
                ind_ret: &[0.0, 0.0],
                buyable: &[true, true],
                sellable: &[false, true],
                prev_close: &[10.0, 10.0],
                vwap: &[10.0, 10.0],
                is_rebalance: &[true, true],
            },
        ];

        let snapshots = run_slices(&days, Config::new(2, 0.0, 0.0))
            .unwrap()
            .snapshots;

        assert!((snapshots[1].turnover - 0.4).abs() < 1e-15);
        assert_eq!(snapshots[1].holding_count, 2);
    }

    #[test]
    fn unbuyable_asset_leaves_cash_unchanged() {
        let days = [DailySlice {
            weight: &[0.4, 0.0],
            ovn_ret: &[0.0, 0.0],
            ind_ret: &[0.0, 0.0],
            buyable: &[false, true],
            sellable: &[true, true],
            prev_close: &[10.0, 10.0],
            vwap: &[10.0, 10.0],
            is_rebalance: &[true, true],
        }];

        let snapshots = run_slices(&days, Config::new(2, 0.0, 0.0))
            .unwrap()
            .snapshots;

        assert_eq!(snapshots[0].cash, 1.0);
        assert_eq!(snapshots[0].turnover, 0.0);
    }

    #[test]
    fn fees_reduce_nav_by_traded_absolute_value() {
        let days = [DailySlice {
            weight: &[0.4, 0.0],
            ovn_ret: &[0.0, 0.0],
            ind_ret: &[0.0, 0.0],
            buyable: &[true, true],
            sellable: &[true, true],
            prev_close: &[10.0, 10.0],
            vwap: &[10.0, 10.0],
            is_rebalance: &[true, true],
        }];

        let snapshots = run_slices(&days, Config::new(2, 0.0, 0.01))
            .unwrap()
            .snapshots;

        assert!((snapshots[0].nav - 0.996).abs() < 1e-15);
    }

    #[test]
    fn fills_buy_when_cost_equals_remaining_cash() {
        let days = [DailySlice {
            weight: &[0.5, 0.5],
            ovn_ret: &[0.0, 0.0],
            ind_ret: &[0.0, 0.0],
            buyable: &[true, true],
            sellable: &[true, true],
            prev_close: &[10.0, 10.0],
            vwap: &[10.0, 10.0],
            is_rebalance: &[true, true],
        }];

        let snapshots = run_slices(&days, Config::new(2, 0.0, 0.0))
            .unwrap()
            .snapshots;

        assert_eq!(snapshots[0].cash, 0.0);
        assert!((snapshots[0].turnover - 1.0).abs() < 1e-15);
        assert_eq!(snapshots[0].holding_count, 2);
    }

    #[test]
    fn stops_after_first_negative_cash_snapshot() {
        let days = vec![
            DailySlice {
                weight: &[0.4],
                ovn_ret: &[0.0],
                ind_ret: &[0.0],
                buyable: &[true],
                sellable: &[true],
                prev_close: &[10.0],
                vwap: &[10.0],
                is_rebalance: &[true],
            },
            DailySlice {
                weight: &[0.0],
                ovn_ret: &[0.0],
                ind_ret: &[0.0],
                buyable: &[true],
                sellable: &[true],
                prev_close: &[10.0],
                vwap: &[10.0],
                is_rebalance: &[true],
            },
            DailySlice {
                weight: &[0.0],
                ovn_ret: &[0.0],
                ind_ret: &[0.0],
                buyable: &[true],
                sellable: &[true],
                prev_close: &[10.0],
                vwap: &[10.0],
                is_rebalance: &[true],
            },
        ];

        let outcome = run_slices(&days, Config::new(1, 3.0, 0.0)).unwrap();

        assert_eq!(outcome.snapshots.len(), 2);
        assert!(outcome.snapshots[1].cash < -0.00001);
        let halt = outcome.halt.unwrap();
        assert_eq!(halt.day_index, 1);
        assert_eq!(halt.cash, outcome.snapshots[1].cash);
    }

    #[test]
    fn rejects_non_finite_overnight_state_with_context() {
        let days = [DailySlice {
            weight: &[0.0],
            ovn_ret: &[f64::INFINITY],
            ind_ret: &[0.0],
            buyable: &[true],
            sellable: &[true],
            prev_close: &[10.0],
            vwap: &[10.0],
            is_rebalance: &[false],
        }];

        let error = run_slices(&days, Config::new(1, 0.0, 0.0)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("day_index=0"));
        assert!(message.contains("asset_index=0"));
        assert!(message.contains("stage=overnight_settlement"));
        assert!(message.contains("reason=NONFINITE_HOLDING"));
    }

    #[test]
    fn rejects_non_finite_weight_target_with_context() {
        let days = [DailySlice {
            weight: &[f64::INFINITY],
            ovn_ret: &[0.0],
            ind_ret: &[0.0],
            buyable: &[true],
            sellable: &[true],
            prev_close: &[10.0],
            vwap: &[10.0],
            is_rebalance: &[true],
        }];

        let message = run_slices(&days, Config::new(1, 0.0, 0.0))
            .unwrap_err()
            .to_string();
        assert!(message.contains("stage=sell_target"));
        assert!(message.contains("reason=NONFINITE_TARGET_DIFFERENCE"));
    }

    #[test]
    fn rejects_non_finite_intraday_state_with_context() {
        let days = [
            DailySlice {
                weight: &[0.4],
                ovn_ret: &[0.0],
                ind_ret: &[0.0],
                buyable: &[true],
                sellable: &[true],
                prev_close: &[10.0],
                vwap: &[10.0],
                is_rebalance: &[true],
            },
            DailySlice {
                weight: &[0.4],
                ovn_ret: &[0.0],
                ind_ret: &[f64::INFINITY],
                buyable: &[true],
                sellable: &[true],
                prev_close: &[10.0],
                vwap: &[10.0],
                is_rebalance: &[false],
            },
        ];

        let message = run_slices(&days, Config::new(1, 0.0, 0.0))
            .unwrap_err()
            .to_string();
        assert!(message.contains("day_index=1"));
        assert!(message.contains("stage=intraday_settlement"));
        assert!(message.contains("reason=NONFINITE_HOLDING"));
    }
}

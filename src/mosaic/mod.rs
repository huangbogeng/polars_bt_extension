//! Daily cross-sectional portfolio plugin.
//!
//! The Python wrapper materializes sorted numeric and Boolean columns and
//! passes dense fixed-width daily slices. Execution stays eager and row-order
//! based; no joins, hashing, or asset identifiers are used inside Rust.

#![expect(
    missing_docs,
    reason = "polars_expr generates undocumented FFI wrapper functions"
)]

mod diagnostics;
mod engine;
mod output;
mod portfolio;

use diagnostics::{inspect_inputs, DiagnosticInputs};
use engine::{run_slices, Config, DailySlice};
use output::build_output;
use polars::prelude::*;
use pyo3_polars::derive::polars_expr;
use serde::Deserialize;

use crate::diagnostics::{emit, verbose_enabled, Level};

/// Return the output schema for one completed Mosaic day.
///
/// The input `date` dtype is preserved; all other fields are fixed snapshot
/// columns.
pub fn output_type_mosaic(input_fields: &[Field]) -> PolarsResult<Field> {
    polars_ensure!(!input_fields.is_empty(), ComputeError: "mosaic requires date input");
    Ok(Field::new(
        "mosaic".into(),
        DataType::Struct(vec![
            Field::new("date".into(), input_fields[0].dtype().clone()),
            Field::new("cash".into(), DataType::Float64),
            Field::new("nav".into(), DataType::Float64),
            Field::new("turnover".into(), DataType::Float64),
            Field::new("holding_count".into(), DataType::Int64),
        ]),
    ))
}

/// Keyword arguments passed from the Python wrapper to the Mosaic plugin.
#[derive(Deserialize)]
pub struct MosaicKwargs {
    asset_num: usize,
    st_fee: f64,
    lg_fee: f64,
}

fn boolean_values(series: &Series) -> PolarsResult<Vec<bool>> {
    let values = series.bool()?;
    polars_ensure!(
        values.null_count() == 0,
        ComputeError: "mosaic Boolean inputs cannot contain nulls"
    );
    Ok(values.no_null_iter().collect())
}

fn numeric_values<'a>(series: &'a Series, name: &str) -> PolarsResult<&'a [f64]> {
    let values = series.f64()?;
    polars_ensure!(
        values.null_count() == 0,
        ComputeError: "mosaic numeric input {name} cannot contain nulls"
    );
    values.cont_slice()
}

/// Execute the Mosaic daily portfolio backtest.
///
/// `inputs` must contain nine equal-length columns in wrapper order: `date`,
/// `weight`, `ovn_ret`, `ind_ret`, `buyable`, `sellable`, `prev_close`, `vwap`,
/// and `is_rebalance`. Rows are interpreted as `asset_num`-wide date blocks.
/// Returns one `mosaic` Struct row per completed day, truncated early when
/// negative cash triggers the stop.
#[polars_expr(output_type_func=output_type_mosaic)]
pub fn mosaic(inputs: &[Series], kwargs: MosaicKwargs) -> PolarsResult<Series> {
    polars_ensure!(inputs.len() == 9, ComputeError: "mosaic requires exactly 9 inputs");
    polars_ensure!(kwargs.asset_num > 0, ComputeError: "asset_num must be positive");
    polars_ensure!(
        kwargs.st_fee.is_finite() && kwargs.st_fee >= 0.0,
        ComputeError: "st_fee must be finite and non-negative"
    );
    polars_ensure!(
        kwargs.lg_fee.is_finite() && kwargs.lg_fee >= 0.0,
        ComputeError: "lg_fee must be finite and non-negative"
    );

    let row_count = inputs[0].len();
    polars_ensure!(
        inputs.iter().all(|series| series.len() == row_count),
        ShapeMismatch: "all mosaic inputs must have equal length"
    );
    polars_ensure!(
        row_count.is_multiple_of(kwargs.asset_num),
        ShapeMismatch: "row count must be divisible by asset_num"
    );

    let weight_series = inputs[1].rechunk();
    let ovn_ret_series = inputs[2].rechunk();
    let ind_ret_series = inputs[3].rechunk();
    let prev_close_series = inputs[6].rechunk();
    let vwap_series = inputs[7].rechunk();

    let weight = numeric_values(&weight_series, "weight")?;
    let ovn_ret = numeric_values(&ovn_ret_series, "ovn_ret")?;
    let ind_ret = numeric_values(&ind_ret_series, "ind_ret")?;
    let prev_close = numeric_values(&prev_close_series, "prev_close")?;
    let vwap = numeric_values(&vwap_series, "vwap")?;
    let buyable = boolean_values(&inputs[4])?;
    let sellable = boolean_values(&inputs[5])?;
    let is_rebalance = boolean_values(&inputs[8])?;

    let day_count = row_count / kwargs.asset_num;
    let verbose = verbose_enabled();
    if verbose {
        emit(
            "mosaic",
            Level::Info,
            "start",
            &[
                ("rows", row_count.to_string()),
                ("days", day_count.to_string()),
                ("assets", kwargs.asset_num.to_string()),
            ],
        );

        let report = inspect_inputs(
            &inputs[0],
            DiagnosticInputs {
                weight,
                ovn_ret,
                ind_ret,
                prev_close,
                vwap,
                is_rebalance: &is_rebalance,
            },
            kwargs.asset_num,
        )?;
        let summary = report.summary_fields();
        if !summary.is_empty() {
            emit("mosaic", Level::Warn, "input_summary", &summary);
        }
        for first in report.first_diagnostics() {
            let mut fields = vec![
                ("code", first.code.to_string()),
                ("day_index", first.location.day_index.to_string()),
            ];
            if let Some(asset_index) = first.location.asset_index {
                fields.push(("asset_index", asset_index.to_string()));
            }
            emit("mosaic", Level::Warn, "first", &fields);
        }
    }

    let mut days = Vec::with_capacity(day_count);
    for start in (0..row_count).step_by(kwargs.asset_num) {
        let end = start + kwargs.asset_num;
        days.push(DailySlice {
            weight: &weight[start..end],
            ovn_ret: &ovn_ret[start..end],
            ind_ret: &ind_ret[start..end],
            buyable: &buyable[start..end],
            sellable: &sellable[start..end],
            prev_close: &prev_close[start..end],
            vwap: &vwap[start..end],
            is_rebalance: &is_rebalance[start..end],
        });
    }

    let outcome = run_slices(
        &days,
        Config::new(kwargs.asset_num, kwargs.st_fee, kwargs.lg_fee),
    )?;
    if verbose {
        if let Some(halt) = outcome.halt {
            emit(
                "mosaic",
                Level::Warn,
                "halt",
                &[
                    ("reason", "NEGATIVE_CASH".to_string()),
                    ("day_index", halt.day_index.to_string()),
                    ("cash", halt.cash.to_string()),
                ],
            );
        }
        emit(
            "mosaic",
            Level::Info,
            "finish",
            &[
                ("completed_days", outcome.snapshots.len().to_string()),
                ("expected_days", day_count.to_string()),
            ],
        );
    }
    let snapshots = &outcome.snapshots;
    let date_indices = (0..snapshots.len())
        .map(|day| (day * kwargs.asset_num) as IdxSize)
        .collect::<Vec<_>>();
    let dates = inputs[0].take(&IdxCa::from_vec("date_idx".into(), date_indices))?;

    build_output(dates, snapshots)
}

#[cfg(test)]
mod tests {
    use polars::prelude::*;

    use super::numeric_values;

    #[test]
    fn rejects_nullable_numeric_input_with_public_name() {
        let series = Series::new("weight".into(), [Some(0.5_f64), None]);
        let error = numeric_values(&series, "weight").unwrap_err();

        assert!(error
            .to_string()
            .contains("mosaic numeric input weight cannot contain nulls"));
    }
}

//! Single-pass layout and numeric validation for Tempo input panels.

use std::collections::HashSet;

use polars::prelude::*;

/// Validated dense block layout of a Tempo panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// Number of assets in each complete timestamp block.
    pub asset_num: usize,
    /// Row offset where each timestamp block starts.
    pub starts: Vec<usize>,
}

/// Iterator-based Tempo validation inputs.
///
/// `assets` is streamed row by row instead of collected into a pointer vector;
/// only the canonical first-block asset identifiers are retained.
pub struct ValidationInputs<'a, I> {
    /// Physical microsecond datetime values.
    pub datetimes: &'a [i64],
    /// Asset identifiers aligned with the other columns.
    pub assets: I,
    /// Target weights.
    pub weight: &'a [f64],
    /// Period returns.
    pub period_ret: &'a [f64],
    /// Rebalance flags.
    pub is_rebalance: &'a [bool],
}

/// Validate weights, returns, datetime ordering, block shape, and asset order.
///
/// Checks numeric values and block layout in one pass. Rejects duplicate
/// assets in the first block, incomplete blocks, changed asset order between
/// blocks, non-increasing datetimes, mixed rebalance flags, negative weights,
/// and infinite weights or returns.
pub fn validate_layout<'a, I>(inputs: ValidationInputs<'a, I>) -> PolarsResult<Layout>
where
    I: Iterator<Item = &'a str>,
{
    let row_count = inputs.datetimes.len();
    polars_ensure!(
        inputs.weight.len() == row_count
            && inputs.period_ret.len() == row_count
            && inputs.is_rebalance.len() == row_count,
        ShapeMismatch: "all tempo validation inputs must have equal length"
    );
    if row_count == 0 {
        return Ok(Layout {
            asset_num: 0,
            starts: Vec::new(),
        });
    }

    let rows = inputs
        .datetimes
        .iter()
        .zip(inputs.weight)
        .zip(inputs.period_ret)
        .zip(inputs.is_rebalance)
        .zip(inputs.assets);

    let first_datetime = inputs.datetimes[0];
    let mut current_datetime = first_datetime;
    let mut block_start = 0usize;
    let mut block_len = 0usize;
    let mut block_rebalance = inputs.is_rebalance[0];
    let mut first_block = true;
    let mut asset_num = 0usize;
    let mut canonical: Vec<&'a str> = Vec::new();
    let mut seen: HashSet<&'a str> = HashSet::new();
    let mut starts = Vec::new();

    for (row, ((((&datetime, &weight), &period_ret), &is_rebalance), asset)) in rows.enumerate() {
        polars_ensure!(
            !weight.is_infinite(),
            ComputeError:
            "tempo weight cannot be infinite: row={row} datetime={datetime} asset={asset}"
        );
        polars_ensure!(
            weight.is_nan() || weight >= 0.0,
            ComputeError:
            "tempo weight must be non-negative: row={row} datetime={datetime} asset={asset} \
             weight={weight}"
        );
        polars_ensure!(
            !period_ret.is_infinite(),
            ComputeError:
            "tempo period_ret cannot be infinite: row={row} datetime={datetime} asset={asset}"
        );

        if row > 0 && datetime != current_datetime {
            if first_block {
                asset_num = block_len;
                first_block = false;
            } else {
                let actual = row - block_start;
                polars_ensure!(
                    actual == asset_num,
                    ShapeMismatch:
                    "tempo incomplete asset block: row={block_start} datetime={current_datetime} \
                     expected={asset_num} actual={actual}"
                );
            }
            starts.push(block_start);
            polars_ensure!(
                datetime > current_datetime,
                ComputeError:
                "tempo datetime must be strictly increasing between blocks: \
                 row={row} datetime={datetime} previous={current_datetime}"
            );
            current_datetime = datetime;
            block_start = row;
            block_len = 0;
            block_rebalance = is_rebalance;
        }

        if first_block {
            polars_ensure!(
                seen.insert(asset),
                ComputeError:
                "tempo duplicate asset in first block: row={row} \
                 datetime={first_datetime} asset={asset}"
            );
            polars_ensure!(
                is_rebalance == block_rebalance,
                ComputeError:
                "tempo mixed is_rebalance inside block: row={row} datetime={datetime}"
            );
            canonical.push(asset);
        } else {
            let actual = block_len + 1;
            polars_ensure!(
                block_len < asset_num,
                ShapeMismatch:
                "tempo incomplete asset block: row={block_start} datetime={current_datetime} \
                 expected={asset_num} actual={actual}"
            );
            polars_ensure!(
                is_rebalance == block_rebalance,
                ComputeError:
                "tempo mixed is_rebalance inside block: row={row} datetime={datetime}"
            );
            let expected = canonical[block_len];
            polars_ensure!(
                asset == expected,
                ShapeMismatch:
                "tempo asset order mismatch: row={row} datetime={datetime} \
                 asset={asset} expected={expected}"
            );
        }
        block_len += 1;
    }

    if first_block {
        asset_num = block_len;
    } else {
        let actual = row_count - block_start;
        polars_ensure!(
            actual == asset_num,
            ShapeMismatch:
            "tempo incomplete asset block: row={block_start} datetime={current_datetime} \
             expected={asset_num} actual={actual}"
        );
    }
    starts.push(block_start);

    Ok(Layout { asset_num, starts })
}

#[cfg(test)]
mod tests {
    use super::{validate_layout, ValidationInputs};

    fn inputs<'a>(
        datetimes: &'a [i64],
        assets: &'a [&'a str],
        weight: &'a [f64],
        period_ret: &'a [f64],
        is_rebalance: &'a [bool],
    ) -> ValidationInputs<'a, std::iter::Copied<std::slice::Iter<'a, &'a str>>> {
        ValidationInputs {
            datetimes,
            assets: assets.iter().copied(),
            weight,
            period_ret,
            is_rebalance,
        }
    }

    #[test]
    fn infers_layout_from_complete_ordered_blocks() {
        let assets = ["A", "B", "A", "B"];
        let data = ValidationInputs {
            datetimes: &[1, 1, 2, 2],
            assets: assets.iter().copied(),
            weight: &[0.5, 0.4, 0.0, 0.8],
            period_ret: &[0.0; 4],
            is_rebalance: &[true, true, false, false],
        };

        let layout = validate_layout(data).unwrap();

        assert_eq!(layout.asset_num, 2);
        assert_eq!(layout.starts, vec![0, 2]);
    }

    #[test]
    fn rejects_duplicate_asset_in_first_block() {
        let data = inputs(&[1, 1], &["A", "A"], &[0.5, 0.4], &[0.0; 2], &[true; 2]);

        let error = validate_layout(data).unwrap_err().to_string();

        assert!(error.contains("duplicate asset"));
        assert!(error.contains("row=1"));
        assert!(error.contains("asset=A"));
    }

    #[test]
    fn rejects_changed_asset_order() {
        let data = inputs(
            &[1, 1, 2, 2],
            &["A", "B", "B", "A"],
            &[0.5; 4],
            &[0.0; 4],
            &[true; 4],
        );

        let error = validate_layout(data).unwrap_err().to_string();

        assert!(error.contains("asset order mismatch"));
        assert!(error.contains("row=2"));
        assert!(error.contains("datetime=2"));
        assert!(error.contains("asset=B"));
        assert!(error.contains("expected=A"));
    }

    #[test]
    fn rejects_incomplete_later_block() {
        let data = inputs(
            &[1, 1, 2],
            &["A", "B", "A"],
            &[0.5; 3],
            &[0.0; 3],
            &[true; 3],
        );

        let error = validate_layout(data).unwrap_err().to_string();

        assert!(error.contains("incomplete asset block"));
        assert!(error.contains("datetime=2"));
        assert!(error.contains("expected=2"));
        assert!(error.contains("actual=1"));
    }

    #[test]
    fn rejects_mixed_rebalance_flags() {
        let data = inputs(&[1, 1], &["A", "B"], &[0.5; 2], &[0.0; 2], &[true, false]);

        let error = validate_layout(data).unwrap_err().to_string();

        assert!(error.contains("mixed is_rebalance"));
        assert!(error.contains("row=1"));
    }

    #[test]
    fn rejects_unsorted_datetime_blocks() {
        let data = inputs(
            &[2, 2, 1, 1],
            &["A", "B", "A", "B"],
            &[0.5; 4],
            &[0.0; 4],
            &[true; 4],
        );

        let error = validate_layout(data).unwrap_err().to_string();

        assert!(error.contains("datetime must be strictly increasing"));
        assert!(error.contains("row=2"));
    }

    #[test]
    fn rejects_negative_weight() {
        let data = inputs(&[1, 1], &["A", "B"], &[-0.1, 0.5], &[0.0; 2], &[true; 2]);

        let error = validate_layout(data).unwrap_err().to_string();

        assert!(error.contains("weight must be non-negative"));
        assert!(error.contains("row=0"));
        assert!(error.contains("asset=A"));
    }

    #[test]
    fn rejects_infinite_numeric_input() {
        let data = inputs(
            &[1, 1],
            &["A", "B"],
            &[0.5; 2],
            &[0.0, f64::INFINITY],
            &[true; 2],
        );

        let error = validate_layout(data).unwrap_err().to_string();

        assert!(error.contains("period_ret cannot be infinite"));
        assert!(error.contains("row=1"));
        assert!(error.contains("asset=B"));
    }
}

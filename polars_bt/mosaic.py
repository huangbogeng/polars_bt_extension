from pathlib import Path

import polars as pl
from polars.plugins import register_plugin_function

LIB = Path(__file__).parent


def _expr(value: str | pl.Expr) -> pl.Expr:
    return pl.col(value) if isinstance(value, str) else value


def _numeric_expr(value: str | pl.Expr) -> pl.Expr:
    return _expr(value).cast(pl.Float64).fill_null(float("nan"))


def mosaic(
    date: str | pl.Expr,
    weight: str | pl.Expr,
    ovn_ret: str | pl.Expr,
    ind_ret: str | pl.Expr,
    buyable: str | pl.Expr,
    sellable: str | pl.Expr,
    prev_close: str | pl.Expr,
    vwap: str | pl.Expr,
    is_rebalance: str | pl.Expr,
    *,
    asset_num: int,
    st_fee: float = 6e-4,
    lg_fee: float = 1e-4,
) -> pl.Expr:
    """Run the daily cross-sectional Mosaic backtest as a Polars expression.

    The input must be a materialized, date-major panel sorted by ``(date,
    asset)``, with exactly ``asset_num`` rows per date and a stable asset row
    order across dates. Use the expression with eager ``DataFrame.select``;
    it is non-elementwise and changes output length, returning one ``mosaic``
    Struct row per completed day (or fewer after a negative-cash stop).

    Numeric nulls are converted to NaN before reaching Rust: NaN weights mean
    zero target, NaN returns mean zero return, and NaN or non-positive prices
    prevent execution. Boolean nulls are rejected.

    Args:
        date: Date column used as the first output field and to select row
            dates for each completed day.
        weight: Target portfolio weight for each asset.
        ovn_ret: Overnight return applied before the rebalance.
        ind_ret: Intraday return applied after the rebalance.
        buyable: Whether buying is allowed for each asset.
        sellable: Whether selling is allowed for each asset.
        prev_close: Previous close used as a positive-price eligibility gate.
        vwap: VWAP used as a positive-price eligibility gate.
        is_rebalance: Per-asset rebalance flags; any true triggers rebalancing.
        asset_num: Number of assets in every date block; must be positive.
        st_fee: Sell fee rate; must be finite and non-negative.
        lg_fee: Buy fee rate; must be finite and non-negative.

    Returns:
        A ``pl.Expr`` producing a Struct column with fields ``date``, ``cash``,
        ``nav``, ``turnover``, and ``holding_count``.
    """
    return register_plugin_function(
        args=[
            _expr(date),
            _numeric_expr(weight),
            _numeric_expr(ovn_ret),
            _numeric_expr(ind_ret),
            _expr(buyable).cast(pl.Boolean),
            _expr(sellable).cast(pl.Boolean),
            _numeric_expr(prev_close),
            _numeric_expr(vwap),
            _expr(is_rebalance).cast(pl.Boolean),
        ],
        plugin_path=LIB,
        function_name="mosaic",
        kwargs={"asset_num": asset_num, "st_fee": st_fee, "lg_fee": lg_fee},
        is_elementwise=False,
        changes_length=True,
    )

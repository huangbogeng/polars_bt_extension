from pathlib import Path

import polars as pl
from polars.plugins import register_plugin_function

LIB = Path(__file__).parent


def _expr(value: str | pl.Expr) -> pl.Expr:
    return pl.col(value) if isinstance(value, str) else value


def _numeric_expr(value: str | pl.Expr) -> pl.Expr:
    return _expr(value).cast(pl.Float64).fill_null(float("nan"))


def tempo(
    datetime: str | pl.Expr,
    asset: str | pl.Expr,
    weight: str | pl.Expr,
    period_ret: str | pl.Expr,
    buyable: str | pl.Expr,
    sellable: str | pl.Expr,
    is_rebalance: str | pl.Expr,
    *,
    t1: bool = True,
    st_fee: float = 6e-4,
    lg_fee: float = 1e-4,
) -> pl.Expr:
    """Run the intraday and cross-day Tempo backtest as a Polars expression.

    The input must be a materialized panel sorted by ``(datetime, asset)``.
    Every timestamp must contain the same assets in the same order, with the
    first timestamp defining the canonical asset vector. Use the expression
    with eager ``DataFrame.select``; it is non-elementwise and changes output
    length, returning one ``tempo`` Struct row per input timestamp.

    ``period_ret`` is the return from the preceding timestamp to the current
    one and is applied before any rebalance. ``is_rebalance=False`` marks
    holdings and emits a snapshot without trading. Numeric nulls become NaN
    (NaN weights mean zero target, NaN returns mean zero return); Boolean
    nulls are rejected.

    Args:
        datetime: Timestamp column; cast to microsecond ``Datetime``.
        asset: Asset identifier column; cast to String.
        weight: Long-only target weight for each asset; finite, non-negative,
            or NaN.
        period_ret: Return from the preceding timestamp; must be finite or NaN.
        buyable: Whether buying is allowed at this timestamp.
        sellable: Whether selling is allowed at this timestamp.
        is_rebalance: Whether this timestamp rebalances; must be uniform within
            a timestamp block.
        t1: If true, freeze same-day purchases until the derived trade date
            changes; if false, allow same-day sales.
        st_fee: Sell fee rate; must be finite and non-negative.
        lg_fee: Buy fee rate; must be finite and non-negative.

    Returns:
        A ``pl.Expr`` producing a Struct column with fields ``datetime``,
        ``cash``, ``nav``, ``turnover``, and ``holding_count``.
    """
    datetime_expr = _expr(datetime).cast(pl.Datetime("us"))
    return register_plugin_function(
        args=[
            datetime_expr,
            datetime_expr.dt.date(),
            _expr(asset).cast(pl.String),
            _numeric_expr(weight),
            _numeric_expr(period_ret),
            _expr(buyable).cast(pl.Boolean),
            _expr(sellable).cast(pl.Boolean),
            _expr(is_rebalance).cast(pl.Boolean),
        ],
        plugin_path=LIB,
        function_name="tempo",
        kwargs={"t1": t1, "st_fee": st_fee, "lg_fee": lg_fee},
        is_elementwise=False,
        changes_length=True,
    )

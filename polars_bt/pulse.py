from pathlib import Path

import polars as pl
from polars.plugins import register_plugin_function

LIB = Path(__file__).parent


def pulse(
    ask_price: str | pl.Expr,
    bid_price: str | pl.Expr,
    lg_signal: str | pl.Expr,
    st_signal: str | pl.Expr,
    cl_signal: str | pl.Expr,
    cs_signal: str | pl.Expr,
    time_idx: str | pl.Expr,
    limit_down: str | pl.Expr,
    limit_up: str | pl.Expr,
    step_1_limit: int = 10,
    step_2_limit: int = 5,
    verbose: bool = False,
) -> pl.Expr:
    """Run the Pulse T0 quote/signal matcher as a scalar Polars expression.

    Quote and signal columns are consumed in row/time order. The input must be
    non-empty with valid quote prices, time indices, and first-row daily price
    limits; null signals are treated as inactive. This legacy engine does not
    validate all other null or shape errors before indexed access.

    Args:
        ask_price: Ask quote column; cast to Float64.
        bid_price: Bid quote column; cast to Float64.
        lg_signal: Long entry signal column; cast to UInt8.
        st_signal: Short entry signal column; cast to UInt8.
        cl_signal: Close-long signal column; cast to UInt8.
        cs_signal: Close-short signal column; cast to UInt8.
        time_idx: Per-row event timestamp column; cast to UInt64.
        limit_down: First-row daily lower price limit; cast to Float64.
        limit_up: First-row daily upper price limit; cast to Float64.
        step_1_limit: Maximum flat-entry rounds counted by ``all_signal``.
        step_2_limit: Per-direction exposure limit; also multiplied with
            ``step_1_limit`` for the initial position cap.
        verbose: Print matching diagnostics through the legacy Rust stdout path.

    Returns:
        A ``pl.Expr`` producing one ``output`` Struct row with ``lg_pos``,
        ``st_pos``, ``lg_win``, ``st_win``, ``all_signal``, ``floating_pnl``,
        and ``realized_pnl``.
    """

    def expr(value: str | pl.Expr) -> pl.Expr:
        return pl.col(value) if isinstance(value, str) else value

    return register_plugin_function(
        args=[
            expr(ask_price).cast(pl.Float64),
            expr(bid_price).cast(pl.Float64),
            expr(lg_signal).cast(pl.UInt8),
            expr(st_signal).cast(pl.UInt8),
            expr(cl_signal).cast(pl.UInt8),
            expr(cs_signal).cast(pl.UInt8),
            expr(time_idx).cast(pl.UInt64),
            expr(limit_down).cast(pl.Float64),
            expr(limit_up).cast(pl.Float64),
        ],
        plugin_path=LIB,
        function_name="pulse",
        kwargs={
            "step_1_limit": step_1_limit,
            "step_2_limit": step_2_limit,
            "verbose": verbose,
        },
        is_elementwise=False,
        returns_scalar=True,
    )

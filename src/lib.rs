#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

mod diagnostics;

/// Daily cross-sectional portfolio plugin (`mosaic`).
pub mod mosaic;

/// T0 quote/signal matching plugin (`pulse`).
pub mod pulse;

/// Intraday and cross-day cross-sectional portfolio plugin (`tempo`).
pub mod tempo;

use pyo3::prelude::*;
use pyo3_polars::PolarsAllocator;

/// Internal Python module initialization
#[pymodule]
fn _internal(_py: Python, m: &Bound<PyModule>) -> PyResult<()> {
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}

/// Global allocator for Polars memory management
#[global_allocator]
static ALLOC: PolarsAllocator = PolarsAllocator::new();

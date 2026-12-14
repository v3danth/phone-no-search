//! Phone lookup API server: the Python tool's offline lookup, answered from a
//! precompiled SQLite snapshot (built by scripts/build_db.py).

pub mod data;
pub mod http;
pub mod json;
pub mod lookup;
pub mod numbering;

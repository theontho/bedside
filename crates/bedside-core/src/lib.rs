//! bedside-core: what every part of bedside shares. The OS glue (`sys`, and
//! `win` on Windows), the column codecs, series names, a small JSON reader
//! and writer, civil time and text formatting, and the version.
pub mod codec;
pub mod json;
pub mod series;
pub mod sys;
pub mod textfmt;
pub mod timeutil;
#[cfg(windows)]
pub mod win;

//! The server as an editor meets it: the built program, spoken to over its standard streams.

mod client;
#[cfg(unix)]
mod editing;
mod reference;

//! The server as an editor meets it: the built program, spoken to over its standard streams.

mod analysis;
mod checks;
mod client;
#[cfg(unix)]
mod editing;
mod reference;

#![forbid(unsafe_code)]

//! Telnet DX-cluster server + JSON Lines/WebSocket spot stream.
//! ARCHITECTURE §7-§8.

pub mod backoff;
pub mod band;
pub mod band_plan;
pub mod bounded_io;
pub mod bus;
pub mod client_filter;
pub mod command;
pub mod config;
pub mod health;
pub mod human;
pub mod iac;
pub mod json_stream;
pub mod live_state;
pub mod maidenhead;
pub mod metrics;
pub mod metrics_http;
pub mod pskreporter;
pub mod rate_limit;
pub mod rbn;
pub mod rbn_compare;
pub mod relay;
pub mod sett;
pub mod software;
pub mod spectrum;
pub mod spot_message;
pub mod status;
pub mod status_doc;
pub mod tasks;
pub mod telnet;
pub mod uplink;
pub mod wsjtx_output;

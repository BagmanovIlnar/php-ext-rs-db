//! `rs-db-core`: PHP-agnostic database core — DSN, pool, drivers, SQL parsing,
//! bind values and configuration. Knows nothing about PHP or Zend (bug.md §12D).
pub mod bind_value;
pub mod config;
pub mod driver;
pub mod dsn;
pub mod error;
pub mod metrics;
pub mod pool;
pub mod sql;
pub mod tx;

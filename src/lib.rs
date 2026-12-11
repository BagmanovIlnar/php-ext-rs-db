#![cfg_attr(windows, feature(abi_vectorcall))]
//! `rs_database_connect`: PHP extension bindings in [`php`] on top of the
//! PHP-agnostic `rs-db-core` (dsn, pool, drivers, SQL parser), re-exported here.

pub use rs_db_core::{bind_value, config, driver, dsn, error, metrics, pool, sql, tx};
pub mod php;

use crate::php::bind::RsDataBaseBind;
use crate::php::connect::RsDataBaseConnect;
use crate::php::cursor::RsDataBaseCursor;
use crate::php::lifecycle::{minfo, minit, mshutdown, rinit, rshutdown};
use crate::php::lob::RsDataBaseLob;
use crate::php::prepare::RsDataBasePrepare;
use ext_php_rs::prelude::*;

/// Module entry point: classes, request/module lifecycle hooks, `phpinfo()` section.
///
/// Classes are registered in dependency order (the base exception before its children).
#[php_module]
#[php(startup = "minit")]
pub fn get_module(module: ModuleBuilder) -> ModuleBuilder {
    module
        .class::<RsDataBaseConnect>()
        .class::<RsDataBasePrepare>()
        .class::<RsDataBaseBind>()
        .class::<RsDataBaseCursor>()
        .class::<RsDataBaseLob>()
        .request_startup_function(rinit)
        .request_shutdown_function(rshutdown)
        .shutdown_function(mshutdown)
        .info_function(minfo)
}

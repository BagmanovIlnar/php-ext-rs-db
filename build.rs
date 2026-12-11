use ext_php_rs_build::{emit_check_cfg, emit_rerun_if_env_changed, find_php, PHPInfo};

fn main() {
    emit_rerun_if_env_changed();
    let info = PHPInfo::get(&find_php().expect("php executable")).expect("php -i");
    // ext-php-rs emits `php_zts` only for its own crate; our ZTS branches
    // (pool FIFO wait, phpinfo) need the same flag, from the same detection.
    if info.thread_safety().expect("Thread Safety") {
        println!("cargo:rustc-cfg=php_zts");
    }
    emit_check_cfg();
}

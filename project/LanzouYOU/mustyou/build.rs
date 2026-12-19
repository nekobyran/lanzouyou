//! Keep the Windows 10+ system UCRT, link the compiler-specific runtime locally.
//! Link strategy based on static_vcruntime 3.0.0 (MIT OR Apache-2.0 OR Zlib).
//! https://github.com/ChrisDenton/static_vcruntime

use std::env;

pub fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
        || env::var("PROFILE").as_deref() != Ok("release")
    {
        return;
    }
    println!("cargo::rerun-if-env-changed=MUST_YOU_WINDOWS_CRT");
    let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    if flags.contains("crt-static") || env::var("CARGO_CFG_TARGET_FEATURE")
        .is_ok_and(|s| s.split(',').any(|feature| feature == "crt-static"))
    {
        return;
    }
    match env::var("MUST_YOU_WINDOWS_CRT").as_deref() {
        Ok("system") => return,
        Err(env::VarError::NotPresent) | Ok("portable") => {}
        _ => panic!("MUST_YOU_WINDOWS_CRT must be portable or system"),
    }
    for library in ["msvcrt", "vcruntime", "libucrt"] {
        println!("cargo::rustc-link-arg-bins=/NODEFAULTLIB:{library}.lib");
    }
    for library in ["libcmt", "libvcruntime", "ucrt"] {
        println!("cargo::rustc-link-arg-bins=/DEFAULTLIB:{library}.lib");
    }
}

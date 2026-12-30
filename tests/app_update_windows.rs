#![cfg(windows)]

use browser_harbor::{config, domain, infra};

#[path = "../src/infra/windows/app_update/access.rs"]
mod access;

#[path = "../src/infra/windows/app_update/bootstrap.rs"]
#[allow(
    dead_code,
    reason = "bootstrap admission and launch primitives are partially exercised here"
)]
mod bootstrap;

#[path = "../src/infra/windows/app_update/error.rs"]
mod error;
use error::WinUpdateError;
#[path = "../src/infra/windows/app_update/fixtures.rs"]
mod fixtures;
#[path = "../src/infra/windows/app_update/gate.rs"]
mod gate;
#[path = "../src/infra/windows/app_update/image.rs"]
mod image;
#[path = "../src/infra/windows/app_update/peer.rs"]
#[allow(
    dead_code,
    reason = "production helper orchestration helpers are exercised by lib unit tests"
)]
mod peer;
#[path = "../src/infra/windows/app_update/preflight.rs"]
#[allow(dead_code, reason = "dormant launch has no production caller")]
mod preflight;
#[path = "../src/infra/windows/app_update/preflight_fixtures.rs"]
mod preflight_fixtures;
#[path = "../src/infra/windows/app_update/transaction.rs"]
#[allow(
    dead_code,
    reason = "production helper orchestration is exercised by lib unit tests, not this fixture target"
)]
mod transaction;

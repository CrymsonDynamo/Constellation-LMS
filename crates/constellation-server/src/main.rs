//! Binary wrapper: all server code lives in lib.rs so integration tests can
//! build the router directly (tower oneshot) without spawning a port.
fn main() -> anyhow::Result<()> {
    constellation_server::run_cli()
}

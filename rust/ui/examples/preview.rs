//! Isolated synthetic preview of the GPUI desktop app.
//!
//! Run from the crate directory:
//! `cargo run --example preview`
//!
//! The example forces `SINGCTL_UI_PREVIEW=1` before any thread starts, so it
//! uses only deterministic in-memory data and never opens the control socket,
//! reads real configuration, invokes `singctl update` or touches the network.

fn main() {
    // SAFETY: this is the first statement of `main`, before GPUI or any worker
    // thread is created; no concurrent environment access exists yet.
    unsafe {
        std::env::set_var("SINGCTL_UI_PREVIEW", "1");
    }
    singctl_ui::run();
}

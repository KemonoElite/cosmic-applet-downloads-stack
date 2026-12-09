// SPDX-License-Identifier: GPL-3.0-only

use tracing_subscriber::EnvFilter;

fn main() -> cosmic::iced::Result {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let _ = tracing_log::LogTracer::init();

    tracing::info!("starting Downloads Stack {}", env!("CARGO_PKG_VERSION"));

    cosmic_applet_downloads_stack::run()
}

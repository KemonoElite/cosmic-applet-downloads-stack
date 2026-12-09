// SPDX-License-Identifier: GPL-3.0-only

//! Writes the translated desktop entry to `target/xdgen/`, like pop-os/cosmic-applets does.
//! Name, Comment and Keywords come from the `.ftl` files in `i18n/`.

use std::{error::Error, fs, path::PathBuf};

use xdgen::{App, Context, FluentString};

const APP_ID: &str = "io.github.KemonoElite.CosmicAppletDownloadsStack";
const NAME: &str = "cosmic-applet-downloads-stack";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=i18n");
    println!("cargo::rerun-if-changed=data/{APP_ID}.desktop");
    println!("cargo::rerun-if-env-changed=CARGO_TARGET_DIR");

    let ctx = Context::new("i18n/", NAME)?;
    let contents = App::new(FluentString(NAME))
        .comment(FluentString("cosmic-applet-downloads-stack-comment"))
        .keywords(FluentString("cosmic-applet-downloads-stack-keywords"))
        .expand_desktop(format!("data/{APP_ID}.desktop"), &ctx)?;

    let target_dir =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| "target".into(), PathBuf::from);
    let out_dir = target_dir.join("xdgen");
    fs::create_dir_all(&out_dir)?;
    fs::write(out_dir.join(format!("{APP_ID}.desktop")), contents)?;
    Ok(())
}

//! On macOS, `equipe` carries an Info.plist in its `__TEXT,__info_plist`
//! section, as a command-line tool can: its identifier (the same one its
//! release signature uses, so macOS keeps one identity for it across
//! updates), its version, and the reasons macOS shows when it asks the person
//! something on equipe's behalf — Local Network, for instance, when a member's
//! command reaches a machine on the network.
//!
//! On every target, `PRECHECK_BUILD_HASH` is the SHA-256 of the sources that
//! render and judge a design precheck, so the precheck cache
//! (`src/precheck_cache.rs`) keys its entries by them: a dev build with a
//! changed rule and the installed release of the same version never share one.

use sha2::Digest as _;

/// What renders a precheck and decides its report, relative to this crate.
const PRECHECK_SOURCES: [&str; 6] = ["assets/design/precheck.mjs", "../core/src/design/precheck.rs", "../core/src/design/flows.rs", "../core/src/design_qa.rs", "src/design_qa.rs", "src/precheck_cache.rs"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    precheck_build_hash();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR")).join("Info.plist");
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key>
	<string>equipe</string>
	<key>CFBundleName</key>
	<string>equipe</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
	<key>CFBundleVersion</key>
	<string>{version}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>NSLocalNetworkUsageDescription</key>
	<string>equipe's members reach machines on your network when their work needs it — a dev server, a device, another Mac of yours.</string>
</dict>
</plist>
"#
    );
    std::fs::write(&out, plist).expect("Info.plist written");
    println!("cargo:rustc-link-arg-bin=equipe=-Wl,-sectcreate,__TEXT,__info_plist,{}", out.display());
}

/// `PRECHECK_BUILD_HASH`: SHA-256 over each precheck source's path and
/// bytes, length first.
fn precheck_build_hash() {
    let dir = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let mut hasher = sha2::Sha256::new();
    for rel in PRECHECK_SOURCES {
        println!("cargo:rerun-if-changed={rel}");
        let bytes = std::fs::read(dir.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        for part in [rel.as_bytes(), &bytes] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
    }
    let hash: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    println!("cargo:rustc-env=PRECHECK_BUILD_HASH={hash}");
}

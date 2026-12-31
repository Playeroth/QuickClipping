use std::path::PathBuf;

/// Minimal valid 1x1 transparent 32bpp BMP-in-ICO used only as a build-time placeholder
/// when no custom `.ico` exists (tauri-build on Windows requires an `.ico` path).
/// Release builds strip `RT_ICON`/`RT_GROUP_ICON` afterwards so Windows displays its
/// built-in generic default executable icon, and runtime uses `IDI_APPLICATION`.
#[cfg(windows)]
const PLACEHOLDER_ICO: &[u8] = &[
    // ICONDIR (6 bytes)
    0, 0, 1, 0, 1, 0,
    // ICONDIRENTRY (16 bytes): 1x1, 32bpp, 48 bytes image data at offset 22
    1, 1, 0, 0, 1, 0, 32, 0, 48, 0, 0, 0, 22, 0, 0, 0,
    // BITMAPINFOHEADER (40 bytes): biWidth=1, biHeight=2 (XOR + AND), biBitCount=32
    40, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 1, 0, 32, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    // XOR pixel (1x1 transparent BGRA) + AND mask row (4-byte aligned, bit 7 = transparent)
    0, 0, 0, 0, 0x80, 0, 0, 0,
];

fn configured_windows_icon_path() -> PathBuf {
    let default = PathBuf::from("icons/icon.ico");
    let Ok(raw) = std::fs::read_to_string("tauri.conf.json") else {
        return default;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return default;
    };
    if let Some(icons) = json
        .get("bundle")
        .and_then(|b| b.get("icon"))
        .and_then(|i| i.as_array())
    {
        if let Some(ico) = icons
            .iter()
            .filter_map(|v| v.as_str())
            .find(|s| s.ends_with(".ico"))
        {
            return PathBuf::from(ico);
        }
    }
    default
}

fn main() {
    println!("cargo::rustc-check-cfg=cfg(has_app_icon)");
    println!("cargo:rerun-if-changed=tauri.conf.json");

    let icon_path = configured_windows_icon_path();
    println!("cargo:rerun-if-changed={}", icon_path.display());
    if icon_path != PathBuf::from("icons/icon.ico") {
        println!("cargo:rerun-if-changed=icons/icon.ico");
    }

    if icon_path.is_file() {
        println!("cargo:rustc-cfg=has_app_icon");
        tauri_build::build();
        return;
    }

    #[cfg(windows)]
    {
        let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR not set"));
        let placeholder_path = out_dir.join("quickclipping_no_icon_placeholder.ico");
        std::fs::write(&placeholder_path, PLACEHOLDER_ICO)
            .expect("failed to write build-time placeholder icon");

        tauri_build::try_build(
            tauri_build::Attributes::new().windows_attributes(
                tauri_build::WindowsAttributes::new().window_icon_path(placeholder_path),
            ),
        )
        .expect("error while running tauri-build");
    }

    #[cfg(not(windows))]
    {
        tauri_build::build();
    }
}

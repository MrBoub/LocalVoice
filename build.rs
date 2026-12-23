//! 1. Build id for "Versie" in the window and for the other PC's version
//!    check: the short commit hash on CI (`GITHUB_SHA`), otherwise "dev".
//! 2. Windows resources for the exes: icon, version info and manifest. A
//!    `.res` file is a plain list of records, so it is written here instead
//!    of depending on a crate and a resource compiler.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    let id = commit()
        .map(|s| s.chars().take(7).collect::<String>())
        .filter(|s| s.len() == 7 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .unwrap_or_else(|| "dev".to_string());
    println!("cargo:rustc-env=LV_BUILD={id}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        resources(&id);
    }
}

/// The commit CI builds. For a pull request `GITHUB_SHA` is a temporary merge
/// commit, so the same code would get another version than the build of the
/// branch itself, and two PCs would warn about each other. Its second parent
/// is the real commit. (Read from the commit itself: CI's checkout has no
/// history to ask.)
fn commit() -> Option<String> {
    let sha = std::env::var("GITHUB_SHA").ok()?;
    let raw = Command::new("git").args(["cat-file", "-p", &sha]).output();
    let second_parent = raw.ok().and_then(|o| {
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        let mut parents = text
            .lines()
            .take_while(|l| !l.is_empty())
            .filter_map(|l| l.strip_prefix("parent "))
            .map(str::to_string);
        parents.nth(1)
    });
    Some(second_parent.unwrap_or(sha))
}

fn resources(build: &str) {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let res = out.join("localvoice.res");
    std::fs::write(&res, res_file(build)).expect("write localvoice.res");
    // Microsoft's linker takes a .res as it is, MinGW's wants an object file.
    let linked = if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu") {
        match to_coff(&res, &out.join("localvoice_res.o")) {
            Some(o) => o,
            None => {
                println!("cargo:warning=no windres: the exes get no icon and no manifest");
                return;
            }
        }
    } else {
        res
    };
    println!("cargo:rustc-link-arg-bins={}", linked.display());
}

fn to_coff(res: &Path, obj: &Path) -> Option<PathBuf> {
    ["x86_64-w64-mingw32-windres", "windres"]
        .iter()
        .any(|tool| {
            Command::new(tool)
                .args(["-J", "res", "-O", "coff", "-i"])
                .arg(res)
                .arg("-o")
                .arg(obj)
                .status()
                .is_ok_and(|s| s.success())
        })
        .then(|| obj.to_path_buf())
}

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;

fn res_file(build: &str) -> Vec<u8> {
    // Every .res starts with an empty record.
    let mut f = record(0, 0, &[]);
    let sizes = [16u32, 20, 24, 32, 40, 48, 64, 128];
    let mut group = Vec::new();
    words(&mut group, &[0, 1, sizes.len() as u16]);
    for (i, &n) in sizes.iter().enumerate() {
        let image = icon_image(n);
        let id = i as u16 + 1;
        group.extend([n as u8, n as u8, 0, 0]);
        words(&mut group, &[1, 32]);
        group.extend((image.len() as u32).to_le_bytes());
        words(&mut group, &[id]);
        f.extend(record(RT_ICON, id, &image));
    }
    f.extend(record(RT_GROUP_ICON, 1, &group));
    f.extend(record(RT_VERSION, 1, &version_info(build)));
    f.extend(record(RT_MANIFEST, 1, MANIFEST.as_bytes()));
    f
}

fn words(out: &mut Vec<u8>, w: &[u16]) {
    out.extend(w.iter().flat_map(|v| v.to_le_bytes()));
}

fn align4(v: &mut Vec<u8>) {
    v.resize(v.len().next_multiple_of(4), 0);
}

/// One resource: header (type and name as numbers) plus data.
fn record(kind: u16, name: u16, data: &[u8]) -> Vec<u8> {
    let mut r = Vec::new();
    r.extend((data.len() as u32).to_le_bytes());
    r.extend(32u32.to_le_bytes()); // header size
    words(&mut r, &[0xFFFF, kind, 0xFFFF, name]);
    r.extend(0u32.to_le_bytes()); // data version
    let (flags, language) = if kind == 0 { (0, 0) } else { (0x1030, 0x0409) };
    words(&mut r, &[flags, language]);
    r.extend([0; 8]); // version, characteristics
    r.extend(data);
    align4(&mut r);
    r
}

/// The connected-green disc of the tray with three white sound bars, as the
/// 32-bit bitmap an .ico holds.
fn icon_image(n: u32) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend(40u32.to_le_bytes());
    d.extend(n.to_le_bytes());
    d.extend((2 * n).to_le_bytes()); // colour + mask
    words(&mut d, &[1, 32]);
    d.extend([0; 24]);
    // 4 x 4 samples per pixel against jagged edges; rows run bottom to top.
    let s = 4 * n;
    for y in (0..n).rev() {
        for x in 0..n {
            let (mut disc, mut bar) = (0u32, 0u32);
            for (sy, sx) in (0..4).flat_map(|a| (0..4).map(move |b| (a, b))) {
                let at = |v: u32, k: u32| (4 * v + k) as f32 / s as f32 - 0.5 + 0.5 / s as f32;
                let (u, v) = (at(x, sx), at(y, sy));
                if u * u + v * v <= 0.48 * 0.48 {
                    disc += 1;
                    let half = [(-0.2f32, 0.13), (0.0, 0.26), (0.2, 0.13)];
                    bar += half
                        .iter()
                        .any(|(c, h)| (u - c).abs() < 0.06 && v.abs() < *h)
                        as u32;
                }
            }
            let mix = |green: u32| {
                let sum = bar * 255 + (disc - bar) * green;
                sum.checked_div(disc).unwrap_or(0) as u8
            };
            d.extend([mix(74), mix(184), mix(40), (disc * 255 / 16) as u8]); // BGRA
        }
    }
    // The old 1-bit mask: unused with an alpha channel, but it must be there.
    d.resize(d.len() + (n.div_ceil(32) * 4 * n) as usize, 0);
    d
}

/// A node of the version information tree.
fn node(key: &str, text: bool, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let units = if text { value.len() / 2 } else { value.len() };
    let mut n = Vec::new();
    words(&mut n, &[0, units as u16, text as u16]);
    n.extend(utf16(key));
    align4(&mut n);
    n.extend(value);
    for c in children {
        align4(&mut n);
        n.extend(c);
    }
    let len = n.len() as u16;
    n[..2].copy_from_slice(&len.to_le_bytes());
    n
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn version_info(build: &str) -> Vec<u8> {
    let part = |k: &str| -> u32 {
        let v = std::env::var(format!("CARGO_PKG_VERSION_{k}")).unwrap_or_default();
        v.parse().unwrap_or(0)
    };
    let (high, low) = ((part("MAJOR") << 16) | part("MINOR"), part("PATCH") << 16);
    let mut fixed = Vec::new();
    for v in [
        0xFEEF_04BD, // signature
        0x0001_0000, // structure version
        high,
        low,
        high,
        low,
        0x3F,
        0,
        0x0004_0004, // Windows NT
        1,           // application
        0,
        0,
        0,
    ] {
        fixed.extend(u32::to_le_bytes(v));
    }
    let version = format!("{}+{build}", std::env::var("CARGO_PKG_VERSION").unwrap());
    let strings: Vec<Vec<u8>> = [
        ("FileDescription", "LocalVoice"),
        ("ProductName", "LocalVoice"),
        ("FileVersion", version.as_str()),
        ("ProductVersion", version.as_str()),
    ]
    .iter()
    .map(|(k, v)| node(k, true, &utf16(v), &[]))
    .collect();
    let table = node("040904b0", true, &[], &strings);
    let language = [0x09, 0x04, 0xb0, 0x04];
    node(
        "VS_VERSION_INFO",
        false,
        &fixed,
        &[
            node("StringFileInfo", true, &[], &[table]),
            node(
                "VarFileInfo",
                true,
                &[],
                &[node("Translation", false, &language, &[])],
            ),
        ],
    )
}

/// Sharp at every scaling from the first call on (the tray icon is made
/// before there is a window), current-style message boxes, no admin rights.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#;

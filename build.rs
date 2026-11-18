//! Build id for "Versie" in the window and for the other PC's version check:
//! the short commit hash on CI (`GITHUB_SHA`), otherwise "dev".

fn main() {
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    let id = std::env::var("GITHUB_SHA")
        .ok()
        .map(|s| s.chars().take(7).collect::<String>())
        .filter(|s| s.len() == 7 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .unwrap_or_else(|| "dev".to_string());
    println!("cargo:rustc-env=LV_BUILD={id}");
}

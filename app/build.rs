//! Icona dell'exe (Esplora risorse, barra delle applicazioni, Alt+Tab).

fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    // Numero della build CI letto con option_env! (aggiornamenti automatici).
    println!("cargo:rerun-if-env-changed=CLIPPING_BUILD");
    let n = std::env::var("CLIPPING_BUILD").unwrap_or_default();
    println!("cargo:rustc-env=CLIPPING_BUILD_TEXT={n}");
    // Versione mostrata: serie (es. 0.5) e build da cui parte, da version.txt.
    println!("cargo:rerun-if-changed=version.txt");
    let v = std::fs::read_to_string("version.txt").expect("version.txt");
    let line = v
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .expect("riga della versione");
    let mut parts = line.split_whitespace();
    let series = parts.next().expect("serie");
    let base: u32 = parts
        .next()
        .and_then(|b| b.parse().ok())
        .expect("build base");
    println!("cargo:rustc-env=CLIPPING_SERIES={series}");
    println!("cargo:rustc-env=CLIPPING_SERIES_BASE={base}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/app.ico");
        res.set("ProductName", "Clipping");
        res.set("FileDescription", "Clipping");
        res.compile().expect("risorsa con l'icona dell'exe");
        // Stack di 8 MB per i thread creati senza dimensione (es. quelli di
        // Kvazaar/OpenH264 dentro FFmpeg): 1 MB di default non basta.
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg-bins=/STACK:8388608");
        } else {
            println!("cargo:rustc-link-arg-bins=-Wl,--stack,8388608");
        }
    }
    // Linux: le librerie FFmpeg stanno in `../lib` accanto al binario
    // (AppImage: usr/bin + usr/lib).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,$ORIGIN/../lib");
    }
}

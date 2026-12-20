fn read(path: &str) -> String {
    println!("cargo:rerun-if-changed={path}");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .replace("\r\n", "\n")
}

fn quoted_after(text: &str, prefix: &str) -> Option<String> {
    let rest = &text[text.find(prefix)? + prefix.len()..];
    Some(rest[..rest.find('"')?].to_owned())
}

fn vendored_version(dir: &str, name: &str) -> Option<String> {
    let manifest = read(&format!("{dir}/{name}/Cargo.toml"));
    quoted_after(&manifest, &format!("name = \"{name}\"\nversion = \""))
}

/// Cargo silently ignores a `[patch]` whose version no longer matches, which
/// would quietly drop the fixes in `patches/`, so fail the build instead.
/// CI vendors outside the repo and names the folder in `YTM_PATCHED_CRATES`.
fn check_vendored(lock: &str) {
    println!("cargo:rerun-if-env-changed=YTM_PATCHED_CRATES");
    let dir = std::env::var("YTM_PATCHED_CRATES").unwrap_or_else(|_| "vendor".into());
    let slint = quoted_after(lock, "name = \"i-slint-core-macros\"\nversion = \"");
    let wanted = [
        ("i-slint-common", slint.clone()),
        ("i-slint-core", slint.clone()),
        ("i-slint-backend-winit", slint.clone()),
        ("i-slint-renderer-skia", slint),
        (
            "symphonia-format-mkv",
            quoted_after(lock, "name = \"symphonia-format-mkv\"\nversion = \""),
        ),
    ];
    for (name, version) in wanted {
        let vendored = vendored_version(&dir, name);
        if version != vendored {
            panic!(
                "{name} should be {} but {dir}/{name} is {}; run scripts/vendor-patched.ps1",
                version.as_deref().unwrap_or("unknown"),
                vendored.as_deref().unwrap_or("missing"),
            );
        }
        // Version alone misses a vendor/ left from older patches.
        if read(&format!("{dir}/{name}.patch")) != read(&format!("patches/{name}.patch")) {
            panic!("{dir}/{name} was vendored from other patches; run scripts/vendor-patched.ps1");
        }
    }
}

// Keep skia-safe pinned so the hand-verified D3D12MA ABI in d3d12_allocator.rs stays valid.
fn check_skia_safe(lock: &str) {
    let found = quoted_after(lock, "name = \"skia-safe\"\nversion = \"");
    if found.as_deref() != Some("0.157.0") || lock.matches("name = \"skia-safe\"\n").count() != 1 {
        panic!(
            "skia-safe should be 0.157.0 for d3d12_allocator.rs ABI, found {}",
            found.as_deref().unwrap_or("missing"),
        );
    }
}

/// Rust's own strings per language (only those `src/` uses), packed into one blob
/// each with byte spans, so the exe carries a few relocations rather than thousands.
fn bundle_strings() {
    use std::fmt::Write;

    println!("cargo:rerun-if-changed=lang");
    let parse = |path: &str| po::parse(&read(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    let template = parse("lang/lily.pot");
    let mut codes: Vec<String> = std::fs::read_dir("lang")
        .expect("lang/ reads")
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    // Sorted, as `read_dir`'s order isn't fixed, for `i18n::NAMES` to follow.
    codes.sort();
    let catalogues: Vec<std::collections::HashMap<String, po::Entry>> = codes
        .iter()
        .map(|code| {
            let entries = parse(&format!("lang/{code}/LC_MESSAGES/lily.po"));
            (entries.into_iter())
                .filter(|e| e.context.is_none() && e.translated())
                .map(|e| (e.id.clone(), e))
                .collect()
        })
        .collect();
    let mut string_ids: Vec<&str> = Vec::new();
    let mut plural_ids: Vec<&str> = Vec::new();
    let used = |e: &&po::Entry| e.context.is_none() && e.refs.contains("src/");
    for entry in template.iter().filter(used) {
        if entry.plural.is_some() {
            plural_ids.push(&entry.id);
        } else {
            string_ids.push(&entry.id);
        }
    }
    // By id, for `i18n`'s binary search.
    string_ids.sort_unstable();
    plural_ids.sort_unstable();

    let append_span = |blob: &mut String, s: &str| -> (u32, u16) {
        if s.is_empty() {
            return (0, 0);
        }
        let off = u32::try_from(blob.len()).expect("i18n blob fits u32");
        let len = u16::try_from(s.len()).expect("i18n string fits u16");
        blob.push_str(s);
        (off, len)
    };
    let write_spans = |out: &mut String, spans: &[(u32, u16)]| {
        out.push('[');
        for (i, &(off, len)) in spans.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write!(out, "({off},{len})").unwrap();
        }
        out.push(']');
    };

    let n = codes.len();
    let m = string_ids.len();
    let p = plural_ids.len();
    let mut code = String::with_capacity(64 * 1024);
    writeln!(code, "pub const CODES: [&str; {n}] = {codes:?};").unwrap();

    // Non-plural string keys.
    let mut string_keys_blob = String::new();
    let string_keys: Vec<(u32, u16)> = string_ids
        .iter()
        .map(|&id| append_span(&mut string_keys_blob, id))
        .collect();
    writeln!(
        code,
        "static STRING_KEYS_BLOB: &str = {string_keys_blob:?};"
    )
    .unwrap();
    write!(code, "static STRING_KEYS: [(u32, u16); {m}] = ").unwrap();
    write_spans(&mut code, &string_keys);
    code.push_str(";\n");

    // Per-language string blobs and offset tables (column-major).
    for (lang_idx, cat) in catalogues.iter().enumerate() {
        let mut blob = String::new();
        let offs: Vec<(u32, u16)> = string_ids
            .iter()
            .map(|&id| {
                let s = cat.get(id).map_or("", |e| e.strs[0].as_str());
                append_span(&mut blob, s)
            })
            .collect();
        writeln!(code, "const LANG_BLOB_{lang_idx}: &str = {blob:?};").unwrap();
        write!(code, "static LANG_OFFS_{lang_idx}: [(u32, u16); {m}] = ").unwrap();
        write_spans(&mut code, &offs);
        code.push_str(";\n");
    }
    writeln!(code, "static LANG_TABLES: [LangStrings; {n}] = [").unwrap();
    for lang_idx in 0..n {
        writeln!(
            code,
            "    LangStrings {{ blob: LANG_BLOB_{lang_idx}, offs: &LANG_OFFS_{lang_idx} }},"
        )
        .unwrap();
    }
    code.push_str("];\n");

    // Plural keys.
    let mut plural_keys_blob = String::new();
    let plural_keys: Vec<(u32, u16)> = plural_ids
        .iter()
        .map(|&id| append_span(&mut plural_keys_blob, id))
        .collect();
    writeln!(
        code,
        "static PLURAL_KEYS_BLOB: &str = {plural_keys_blob:?};"
    )
    .unwrap();
    write!(code, "static PLURAL_KEYS: [(u32, u16); {p}] = ").unwrap();
    write_spans(&mut code, &plural_keys);
    code.push_str(";\n");

    // Per-language plural blobs, form spans, and (first, count) indices.
    for (lang_idx, cat) in catalogues.iter().enumerate() {
        let mut blob = String::new();
        let mut forms: Vec<(u32, u16)> = Vec::new();
        let mut index: Vec<(u16, u8)> = Vec::with_capacity(p);
        for &id in &plural_ids {
            if let Some(entry) = cat.get(id) {
                let first = u16::try_from(forms.len()).expect("plural forms fit u16");
                let count = u8::try_from(entry.strs.len()).expect("plural form count fits u8");
                for form in &entry.strs {
                    forms.push(append_span(&mut blob, form));
                }
                index.push((first, count));
            } else {
                index.push((0, 0));
            }
        }
        writeln!(code, "const PLURAL_BLOB_{lang_idx}: &str = {blob:?};").unwrap();
        write!(
            code,
            "static PLURAL_FORMS_{lang_idx}: [(u32, u16); {}] = ",
            forms.len()
        )
        .unwrap();
        write_spans(&mut code, &forms);
        code.push_str(";\n");
        write!(code, "static PLURAL_INDEX_{lang_idx}: [(u16, u8); {p}] = [").unwrap();
        for (i, &(first, count)) in index.iter().enumerate() {
            if i > 0 {
                code.push(',');
            }
            write!(code, "({first},{count})").unwrap();
        }
        code.push_str("];\n");
    }
    writeln!(code, "static PLURAL_TABLES: [LangPlurals; {n}] = [").unwrap();
    for lang_idx in 0..n {
        writeln!(
            code,
            "    LangPlurals {{ blob: PLURAL_BLOB_{lang_idx}, forms: &PLURAL_FORMS_{lang_idx}, index: &PLURAL_INDEX_{lang_idx} }},"
        )
        .unwrap();
    }
    code.push_str("];\n");

    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("strings.rs");
    std::fs::write(out, code).expect("string tables write");
}

#[path = "src/i18n/po.rs"]
mod po;

fn main() {
    let lock = read("Cargo.lock");
    check_vendored(&lock);
    check_skia_safe(&lock);
    bundle_strings();

    // Delay-load bulky Windows DLLs so we skip mapping them until something actually uses them.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-lib=delayimp");
        println!("cargo:rustc-link-arg=/IGNORE:4199");
        for dll in [
            "opengl32.dll",
            "shlwapi.dll",
            "mmdevapi.dll",
            "setupapi.dll",
            "shell32.dll",
            "uiautomationcore.dll",
            "iphlpapi.dll",
        ] {
            println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
        }
    }

    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        // One catalogue serves Slint and Rust, so its entries carry no context.
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_bundled_translations("lang");
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint UI compiles");

    #[cfg(windows)]
    windows_resources();
}

/// Icons, version info and the segment-heap manifest, which only a Windows
/// PE file carries.
#[cfg(windows)]
fn windows_resources() {
    // winresource doesn't tell Cargo to watch the icon.
    println!("cargo:rerun-if-changed=icons/icon.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("icons/icon.ico")
        .set("FileDescription", "Lily")
        .set("ProductName", "Lily")
        // The segment heap hands freed memory back to Windows more readily.
        .set_manifest(
            r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">SegmentHeap</heapType>
    </windowsSettings>
  </application>
</assembly>"#,
        );
    res.compile().expect("Windows resources compile");
}

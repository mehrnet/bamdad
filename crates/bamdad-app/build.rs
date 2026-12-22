use std::path::Path;

fn main() {
    let translations = Path::new("translations");
    let mut languages = Vec::new();
    if let Ok(entries) = std::fs::read_dir(translations) {
        for entry in entries.flatten() {
            let directory = entry.path();
            if !directory.is_dir() {
                continue;
            }
            let domain = directory.join("LC_MESSAGES").join("bamdad-app.po");
            if domain.is_file() {
                if let Some(code) = directory.file_name().and_then(|name| name.to_str()) {
                    if code != "en" {
                        languages.push(code.to_string());
                    }
                }
            }
        }
    }
    languages.sort();
    languages.dedup();
    println!(
        "cargo:rustc-env=BAMDAD_TRANSLATION_LANGUAGES={}",
        languages.join(",")
    );

    let config = slint_build::CompilerConfiguration::new()
        .with_bundled_translations("translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("failed to compile Slint UI");

    // Generate a compact lookup table for the Rust/controller strings that use
    // the same English source strings as the Slint catalog.
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR");
    let mut generated =
        String::from("pub(crate) static RUST_TRANSLATIONS: &[(&str, &[(&str, &str)])] = &[\n");
    for (code, entries) in parse_po_catalogs(translations, &languages) {
        generated.push_str(&format!("    ({:?}, &[\n", code));
        for (source, translated) in entries {
            generated.push_str(&format!("        ({:?}, {:?}),\n", source, translated));
        }
        generated.push_str("    ]),\n");
    }
    generated.push_str("];\n");
    std::fs::write(Path::new(&out_dir).join("rust_translations.rs"), generated)
        .expect("write rust translations");
}

fn parse_po_catalogs(
    translations: &Path,
    languages: &[String],
) -> Vec<(String, Vec<(String, String)>)> {
    let mut catalogs = Vec::new();
    for code in languages {
        let path = translations
            .join(code)
            .join("LC_MESSAGES")
            .join("bamdad-app.po");
        println!("cargo:rerun-if-changed={}", path.display());
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut entries = Vec::new();
        let mut msgid: Option<String> = None;
        for line in text.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("msgid ") {
                msgid = parse_po_literal(rest);
            } else if let Some(rest) = line.strip_prefix("msgstr ") {
                let Some(source) = msgid.take() else {
                    continue;
                };
                let Some(translated) = parse_po_literal(rest) else {
                    continue;
                };
                if !source.is_empty() && !translated.is_empty() && translated != source {
                    entries.push((source, translated));
                }
            }
        }
        entries.sort();
        catalogs.push((code.clone(), entries));
    }
    catalogs
}

fn parse_po_literal(value: &str) -> Option<String> {
    let value = value.trim();
    let inner = value.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            other => out.push(other),
        }
    }
    Some(out)
}

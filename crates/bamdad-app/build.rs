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
    println!("cargo:rustc-env=BAMDAD_TRANSLATION_LANGUAGES={}", languages.join(","));

    let config = slint_build::CompilerConfiguration::new()
        .with_bundled_translations("translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("failed to compile Slint UI");
}

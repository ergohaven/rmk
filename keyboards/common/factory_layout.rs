//! Build-time factory overlay; never changes the saved-map migration boundary.
use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub fn generate(input: &Path, out: &Path) -> PathBuf {
    println!("cargo:rerun-if-env-changed=KEYBOARD_TOML_PATH");
    println!("cargo:rerun-if-changed={}", input.display());
    println!("cargo:rerun-if-changed=../common/factory_layout.rs");
    println!("cargo:rerun-if-changed=../common/factory_layout.json");
    let source = fs::read_to_string(input).expect("factory input");
    let generated = apply(&source, include_str!("factory_layout.json"));
    if generated == source {
        return input.to_path_buf();
    }
    let path = out.join("keyboard_factory.toml");
    fs::write(&path, generated).expect("factory overlay output");
    println!("cargo:rustc-env=KEYBOARD_TOML_PATH={}", path.display());
    path
}

pub fn standalone(out: &Path) {
    let input = env::var_os("KEYBOARD_TOML_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("keyboard.toml"));
    generate(&input, out);
}

pub fn apply(source: &str, policy: &str) -> String {
    let policy = json::parse(policy).expect("shared factory layout policy");
    // These inputs use a single scalar product_id and explicit multiline layers.
    let product = source
        .lines()
        .find_map(|line| line.trim().strip_prefix("product_id = "))
        .expect("factory product_id")
        .trim();
    let product =
        u16::from_str_radix(product.strip_prefix("0x").expect("hex product_id"), 16).expect("factory product_id value");
    if !policy["product_ids"].members().any(|id| id.as_u16() == Some(product)) {
        return source.to_owned();
    }
    let layer = policy["layer"].as_usize().expect("factory layer index");
    let action = policy["action"].as_str().expect("factory action");
    assert!(matches!(action, "No" | "_"), "unsupported factory empty action");
    let layers: Vec<_> = source.split("[[keymap.layer]]").skip(1).collect();
    assert_eq!(layers.len(), layer, "overlay must target the first undefined layer");
    let base_keys = layers[0]
        .split("keys = \"\"\"")
        .nth(1)
        .expect("multiline factory Base keys")
        .split("\"\"\"")
        .next()
        .unwrap();
    let keys = vec![action; base_keys.split_whitespace().count()].join(" ");
    format!("{source}\n\n[[keymap.layer]]\nkeys = \"\"\"\n{keys}\n\"\"\"\n")
}

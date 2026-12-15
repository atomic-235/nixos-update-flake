//! Pure helpers behind the `nixos-update` CLI.

use serde_json::Value;

/// The `shared/<name>` paths of shared's direct flake inputs, sorted by name.
///
/// `nix flake update` only moves top-level inputs, so shared's release flakes
/// have to be refreshed by path. Inputs shared follows (arrays in the lock)
/// and `nixpkgs` are left out. Metadata that cannot be read yields an empty
/// list, which makes the caller fall back to a plain update.
pub fn nested_inputs(metadata_json: &str) -> Vec<String> {
    let Ok(metadata) = serde_json::from_str::<Value>(metadata_json) else {
        return Vec::new();
    };
    let Some(inputs) = metadata
        .pointer("/locks/nodes/shared/inputs")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };

    let mut names: Vec<&str> = inputs
        .iter()
        .filter(|(name, value)| value.is_string() && name.as_str() != "nixpkgs")
        .map(|(name, _)| name.as_str())
        .collect();
    names.sort_unstable();

    names
        .into_iter()
        .map(|name| format!("shared/{name}"))
        .collect()
}

/// Whether an answer to "pull/rebase dotfiles now? [y/N]" confirms.
///
/// The shell pattern this replaces was `[yY]|[yY][eE][sS]`: exactly `y`, `Y`
/// or the three letters of `yes` in any case, with nothing around them.
pub fn wants_rebase(answer: &str) -> bool {
    matches!(
        answer.as_bytes(),
        [b'y' | b'Y'] | [b'y' | b'Y', b'e' | b'E', b's' | b'S']
    )
}

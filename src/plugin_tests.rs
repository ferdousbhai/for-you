//! Static checks for the `ferdousbhai.for-you` Omarchy bar plugin (`plugin/`).
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;

fn plugin_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugin")
}

#[test]
fn manifest_and_i18n_keys_are_valid_and_complete() {
    let dir = plugin_dir();
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["schemaVersion"], 1);
    assert_eq!(manifest["id"], "ferdousbhai.for-you");
    assert_eq!(manifest["entryPoints"]["barWidget"], "Widget.qml");

    let en: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("i18n/en.json")).unwrap()).unwrap();
    let keys: HashSet<&str> = en.as_object().unwrap().keys().map(String::as_str).collect();

    for file in ["Widget.qml", "Card.qml"] {
        let qml = std::fs::read_to_string(dir.join(file)).unwrap();
        // Every referenced strings.t("...") / words.t("...") / words.tn("...") key must exist in i18n/en.json.
        for marker in [".t(\"", ".tn(\""] {
            let mut rest = qml.as_str();
            while let Some(pos) = rest.find(marker) {
                rest = &rest[pos + marker.len()..];
                if let Some(end) = rest.find('"') {
                    let key = &rest[..end];
                    assert!(keys.contains(key), "{file} references missing i18n key \"{key}\"");
                }
            }
        }
        // Never use shell invocation or StyledText/RichText in untrusted feed UI.
        assert!(!qml.contains("sh\", \"-c\""), "{file} must never shell out with sh -c");
        assert!(!qml.contains("bash\", \"-c\""), "{file} must never shell out with bash -c");
        assert!(!qml.contains("Text.RichText"), "{file} must never render RichText");
        assert!(!qml.contains("Text.StyledText"), "{file} must never render StyledText");
    }

    let widget_qml = std::fs::read_to_string(dir.join("Widget.qml")).unwrap();
    assert!(widget_qml.contains("/feed.json"), "Widget.qml must watch runtime feed.json for instant open");
    assert!(widget_qml.contains("feedLive"), "Widget.qml must guard CLI fallback on feedLive");
    assert!(widget_qml.contains("formatAgentCommand"), "Widget.qml must substitute {{prompt}} in harness-agnostic agentCommand");
    assert!(!widget_qml.to_ascii_lowercase().contains("ghost"), "Widget.qml must stay harness-agnostic");
}

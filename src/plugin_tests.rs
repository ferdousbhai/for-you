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
    assert_eq!(manifest["kinds"], serde_json::json!(["service", "bar-widget"]));
    assert_eq!(manifest["entryPoints"]["service"], "Glow.qml");
    assert_eq!(manifest["entryPoints"]["barWidget"], "Widget.qml");

    let en: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("i18n/en.json")).unwrap()).unwrap();
    let keys: HashSet<&str> = en.as_object().unwrap().keys().map(String::as_str).collect();
    let mut used_keys: HashSet<String> = HashSet::new();

    for file in ["Widget.qml", "Card.qml", "Glow.qml"] {
        let qml = std::fs::read_to_string(dir.join(file)).unwrap();
        // Every referenced strings.t("...") / words.t("...") / words.tn("...") key must exist in i18n/en.json.
        for marker in [".t(\"", ".tn(\""] {
            let mut rest = qml.as_str();
            while let Some(pos) = rest.find(marker) {
                rest = &rest[pos + marker.len()..];
                if let Some(end) = rest.find('"') {
                    let key = &rest[..end];
                    assert!(keys.contains(key), "{file} references missing i18n key \"{key}\"");
                    used_keys.insert(key.to_string());
                }
            }
        }
        // Never use shell invocation or StyledText/RichText in untrusted feed UI.
        assert!(!qml.contains("sh\", \"-c\""), "{file} must never shell out with sh -c");
        assert!(!qml.contains("bash\", \"-c\""), "{file} must never shell out with bash -c");
        assert!(!qml.contains("Text.RichText"), "{file} must never render RichText");
        assert!(!qml.contains("Text.StyledText"), "{file} must never render StyledText");
    }

    for key in &keys {
        assert!(used_keys.contains(*key), "plugin/i18n/en.json contains unused key \"{key}\"");
    }

    let card_qml = std::fs::read_to_string(dir.join("Card.qml")).unwrap();
    assert!(card_qml.contains("component Plain: Text {\n    textFormat: Text.PlainText"), "Card.qml must define Plain with Text.PlainText");
    let bare_text_count = card_qml.matches("Text {").count();
    assert_eq!(bare_text_count, 1, "Card.qml must render all text via Plain (Text.PlainText), found {bare_text_count} Text blocks");

    let widget_qml = std::fs::read_to_string(dir.join("Widget.qml")).unwrap();
    assert!(widget_qml.contains("/feed.json"), "Widget.qml must watch runtime feed.json for instant open");
    assert!(widget_qml.contains("feedLive"), "Widget.qml must guard CLI fallback on feedLive");
    assert!(widget_qml.contains("maxStateBytes"), "Widget.qml must enforce byte cap on state.json");
    assert!(widget_qml.contains("maxFeedBytes"), "Widget.qml must enforce byte cap on feed.json");
    assert!(widget_qml.contains("maxCliBytes"), "Widget.qml must enforce byte cap on CLI JSON output");
    assert!(widget_qml.contains("formatAgentCommand"), "Widget.qml must substitute {{prompt}} in harness-agnostic agentCommand");
    assert!(!widget_qml.contains(".replace(\"{prompt}\""), "Widget.qml must avoid JS $&-expanding String.replace for prompt substitution");
    let prefill_start = widget_qml.find("function prefillForYou(").expect("Widget.qml must define prefillForYou");
    let prefill_end = widget_qml[prefill_start..].find("\n  }\n").map(|i| prefill_start + i).expect("prefillForYou must terminate cleanly");
    let prefill_body = &widget_qml[prefill_start..prefill_end];
    assert!(
        prefill_body.contains("Quickshell.execDetached("),
        "prefillForYou must launch each Ask agent run detached so separate windows run concurrently"
    );
    assert!(prefill_body.contains("MALLOC_CONF: null"), "prefillForYou must unset Quickshell's MALLOC_CONF for launched agents");
    assert!(!prefill_body.contains(".running = false"), "prefillForYou must never stop a running agent process to launch another");
    assert!(!widget_qml.contains("launchingAgent"), "Widget.qml must not reuse a single Process for Ask agent launches");
    assert!(
        widget_qml.contains("openForYou") && widget_qml.contains("\"open\", \"-q\", \"--\""),
        "Widget.qml must open items via direct argv `for-you open -q -- <id>`"
    );
    assert!(
        widget_qml.contains("openingForYou") && widget_qml.contains("Open failed"),
        "Widget.qml must surface open failures instead of silently closing"
    );
    assert!(
        widget_qml.contains("cancelWait") && widget_qml.contains("\"wait\", \"remove\", \"-q\", \"--\""),
        "Widget.qml must cancel waits via direct argv"
    );
    assert!(
        card_qml.contains("glyph: \"✕\"")
            && card_qml.contains("action.dismiss")
            && card_qml.contains("Accessible.name: tile.tooltip")
            && widget_qml.contains("\"dismiss\", \"-q\", \"--\""),
        "Card.qml and Widget.qml must expose quiet accessible ✕ Dismiss wired to `for-you dismiss -q -- <id>`"
    );
    assert!(
        prefill_body.contains("\"act\", \"-q\", \"--\", cleanId, \"handle\""),
        "prefillForYou must record handled supervision signal via `for-you act -q -- <id> handle`"
    );
    assert!(card_qml.contains("card.for-you.waits"), "Card.qml must render active waits drawer");
    assert!(
        card_qml.contains("card.for-you.now")
            && card_qml.contains("action.notUrgent")
            && widget_qml.contains("\"not_urgent\"")
            && widget_qml.contains("immediatePeekTimer")
            && widget_qml.contains("interval: 6000")
            && widget_qml.contains("active: root.immediateWaiting"),
        "Card.qml and Widget.qml must wire the immediate Now badge, 6s non-focus-stealing peek, and breathing urgent bar glyph"
    );

    let glow_qml = std::fs::read_to_string(dir.join("Glow.qml")).unwrap();
    assert!(
        glow_qml.contains("WlrLayershell.namespace: \"for-you-immediate\"")
            && glow_qml.contains("mask: Region {}")
            && glow_qml.contains("WlrKeyboardFocus.None")
            && glow_qml.contains("across * 0.82")
            && glow_qml.contains("#e64553")
            && !glow_qml.contains("#e0af68")
            && !glow_qml.contains("Commons.Color.warning"),
        "Glow.qml must render click-through top-lit crimson-scarlet perimeter sweep distinct from honey-gold"
    );
    assert!(!widget_qml.to_ascii_lowercase().contains("ghost"), "Widget.qml must stay harness-agnostic");
    assert!(!glow_qml.to_ascii_lowercase().contains("ghost"), "Glow.qml must stay harness-agnostic");
}

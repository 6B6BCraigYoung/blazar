use tauri::ipc::Origin;

// Construct the production build context, including its compiled assets and
// resolved permissions. This does not create an App, webview, Hub, or account.
#[test]
fn packaged_account_import_capability_requires_a_local_credential_window() {
    let mut context: tauri::Context<tauri::Wry> = tauri::generate_context!();
    for asset in [
        "account-import.html",
        "account-import.js",
        "account-import.css",
    ] {
        assert!(context.assets().get(&asset.into()).is_some(), "{asset}");
    }
    let authority = context.runtime_authority_mut();
    let remote = Origin::Remote {
        url: "http://127.0.0.1:7777/account-import.html".parse().unwrap(),
    };
    let external = Origin::Remote {
        url: "https://example.invalid/account-import.html"
            .parse()
            .unwrap(),
    };
    let allows = |command, label, origin| {
        authority
            .resolve_access(command, label, label, origin)
            .is_some()
    };

    for command in ["account_import_context", "save_account_import"] {
        for window in [
            "account-import-create",
            "account-import-replace-claude-default",
        ] {
            assert!(allows(command, window, &Origin::Local));
            assert!(!allows(command, window, &remote));
            assert!(!allows(command, window, &external));
        }
        for window in [
            "main",
            "account-import",
            "account-import-create-extra",
            "workspace",
        ] {
            assert!(!allows(command, window, &Origin::Local));
            assert!(!allows(command, window, &remote));
        }
    }
    for command in [
        "hub_mode",
        "set_hub_mode",
        "open_account_import",
        "open_path",
        "forward_port",
        "snapshot_webview",
        "save_download",
        "plugin:shell|spawn",
        "plugin:webview|create_webview_window",
    ] {
        assert!(
            !allows(command, "account-import-create", &Origin::Local),
            "{command}"
        );
    }
    assert!(allows("hub_mode", "main", &Origin::Local));
}

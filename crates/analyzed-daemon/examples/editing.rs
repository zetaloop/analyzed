use std::{env, thread};

use lsp_server::{Connection, Message, Notification, Request};
use ra_ap_rust_analyzer::run_shared_rust_analyzer_lsp_session;
use serde_json::{Value, json};
use url::Url;
use xshell::Shell;

fn notify(client: &Connection, method: &str, params: Value) {
    let notification = Notification::new(method.into(), params);
    client.sender.send(notification.into()).unwrap();
}

fn request(client: &Connection, method: &str, params: Value) -> Value {
    let request = Request::new(1.into(), method.into(), params);
    client.sender.send(request.into()).unwrap();
    loop {
        if let Message::Response(response) = client.receiver.recv().unwrap() {
            assert!(response.error.is_none(), "{response:?}");
            return response.result.unwrap();
        }
    }
}

fn main() -> anyhow::Result<()> {
    let sh = Shell::new()?;
    let project = sh.create_temp_dir()?;
    let root = project.path();
    let file = root.join("src/lib.rs");
    let uri = Url::from_file_path(&file).unwrap();
    let text = "pub fn number() -> u16 { 1 }\npub fn call() { let result = number(); }\n";
    sh.write_file(
        root.join("Cargo.toml"),
        "[package]\nname = \"example\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )?;
    sh.write_file(&file, text)?;

    let hover = |client: &Connection, ty: &str| {
        let result = request(
            client,
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri.as_str() },
                "position": { "line": 1, "character": 30 }
            }),
        );
        assert!(result.to_string().contains(ty), "{result}");
    };
    let open = || {
        let (server, client) = Connection::memory();
        let cwd = root.to_owned();
        let thread = thread::spawn(move || {
            run_shared_rust_analyzer_lsp_session(server, env::vars_os().collect(), cwd, None)
        });
        request(
            &client,
            "initialize",
            json!({
                "capabilities": { "experimental": { "serverStatusNotification": true } },
                "initializationOptions": {
                    "cachePriming": { "enable": false },
                    "cargo": { "sysroot": null, "buildScripts": { "enable": false } },
                    "procMacro": { "enable": false }
                }
            }),
        );
        notify(&client, "initialized", json!({}));
        loop {
            if let Message::Notification(n) = client.receiver.recv().unwrap()
                && n.method == "experimental/serverStatus"
                && n.params["quiescent"] == true
            {
                assert_eq!(n.params["health"], "ok", "{}", n.params);
                break;
            }
        }
        notify(
            &client,
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri.as_str(), "languageId": "rust", "version": 1, "text": text }
            }),
        );
        hover(&client, "u16");
        (client, thread)
    };

    let (a, first) = open();
    let (b, second) = open();
    for (i, ty) in ["u32", "u64", "u16"]
        .into_iter()
        .cycle()
        .take(30)
        .enumerate()
    {
        notify(
            &a,
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri.as_str(), "version": i + 2 },
                "contentChanges": [{ "text": text.replace("u16", ty) }]
            }),
        );
        hover(&a, ty);
        hover(&b, "u16");
    }
    for (client, thread) in [(a, first), (b, second)] {
        request(&client, "shutdown", Value::Null);
        notify(&client, "exit", Value::Null);
        thread.join().unwrap()?;
    }
    Ok(())
}

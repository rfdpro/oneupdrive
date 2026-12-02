#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use oneup_graph::Page;
use oneup_remote::organization::apply_checkpointed_page;
use oneup_rules::ExcludeSet;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::*;

fn file(id: &str, content: &str) -> Value {
    json!({
        "id": id, "name": format!("{id}.txt"), "size": content.len(), "eTag": "v1",
        "parentReference": {"driveId": "d", "id": "folder"},
        "file": {"hashes": {"quickXorHash": oneup_hash::quick_xor_hash_base64(content.as_bytes())}},
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an interactive Windows Cloud Files session"]
async fn explorer_views_browse_and_hydrate_independently() {
    let fixture = tempfile::tempdir().unwrap();
    let namespace = fixture.path().join("lab-namespace");
    let ready = Arc::new(AtomicUsize::new(0));
    tokio::join!(
        exercise_view(&namespace, "business", "business", "Business file\r\n", Arc::clone(&ready)),
        exercise_view(&namespace, "sharepoint", "documentLibrary", "SharePoint file\r\n", ready),
    );
}

async fn exercise_view(
    namespace: &Path,
    profile_name: &str,
    drive_type: &'static str,
    content: &'static str,
    ready: Arc<AtomicUsize>,
) {
    let view_path = namespace.join(format!("profile-{profile_name}")).join("explorer");
    let tenant = "11112222-3333-4444-aaaa-abcdef123456".parse().unwrap();
    let profile =
        Arc::new(OrgProfileStore::open(namespace, profile_name, &tenant, "user", "app", SCOPE, true).unwrap());
    let binding = profile.inventory_binding("d", "r").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1.0", listener.local_addr().unwrap());
    let root = json!({"id": "r", "name": "root", "folder": {}, "root": {}});
    let folder =
        json!({"id": "folder", "name": "Folder", "folder": {}, "parentReference": {"driveId": "d", "id": "r"}});
    let delta = format!("{base}/drives/d/root/delta?token=fixture");
    let page: Page = serde_json::from_value(
        json!({"value":[root,folder,file("good", content),file("bad", content)], "@odata.deltaLink":delta}),
    )
    .unwrap();
    let sealed = crate::org_read::seal_bookmark(&binding, &delta).unwrap();
    {
        let mut inventory = profile.open_inventory().unwrap();
        apply_checkpointed_page(&mut inventory, &ExcludeSet::none(), &binding, "r", None, &sealed, Ok(&page)).unwrap();
    }

    let downloads = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&downloads);
    let location = base.clone();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let route = line.split_ascii_whitespace().nth(1).unwrap().split('?').next().unwrap().to_owned();
            loop {
                line.clear();
                if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let (status, headers, body) = match route.as_str() {
                "/v1.0/drives/d" => ("200 OK", String::new(), json!({"id":"d","driveType":drive_type}).to_string()),
                "/v1.0/drives/d/root" => ("200 OK", String::new(), root.to_string()),
                "/v1.0/drives/d/items/folder" => ("200 OK", String::new(), folder.to_string()),
                "/v1.0/drives/d/items/good" => ("200 OK", String::new(), file("good", content).to_string()),
                "/v1.0/drives/d/items/bad" => ("200 OK", String::new(), file("bad", content).to_string()),
                "/v1.0/drives/d/items/good/content" => {
                    ("302 Found", format!("Location: {location}/payload/good\r\n"), String::new())
                }
                "/v1.0/drives/d/items/bad/content" => {
                    ("302 Found", format!("Location: {location}/payload/bad\r\n"), String::new())
                }
                "/v1.0/payload/good" => {
                    requests.fetch_add(1, Relaxed);
                    ("200 OK", String::new(), content.into())
                }
                "/v1.0/payload/bad" => {
                    requests.fetch_add(1, Relaxed);
                    ("200 OK", String::new(), "x".repeat(content.len()))
                }
                _ => panic!("unexpected fixture request"),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.get_mut().write_all(response.as_bytes()).await.unwrap();
        }
    });
    let graph = Arc::new(Graph::for_tests(&base, 1).await);
    let (finish, finished) = tokio::sync::oneshot::channel();
    let shown = view_path.clone();
    let user = tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        while provider::registration(&shown).is_none() {
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }
        ready.fetch_add(1, Relaxed);
        while ready.load(Relaxed) < 2 {
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }
        // The provider connects immediately after registration.
        std::thread::sleep(Duration::from_millis(200));
        let root = cmd(&shown, &["dir", "/b"]);
        assert!(root.status.success(), "{:?}", root.stderr);
        assert!(String::from_utf8_lossy(&root.stdout).contains("Folder"));
        let folder = shown.join("Folder");
        let nested = cmd(&folder, &["dir", "/b"]);
        assert!(nested.status.success(), "{:?}", nested.stderr);
        assert!(String::from_utf8_lossy(&nested.stdout).contains("good.txt"));
        assert_eq!(downloads.load(Relaxed), 0);
        let good = read_file(&folder, "good.txt");
        assert!(good.status.success(), "{:?}", good.stderr);
        assert_eq!(good.stdout, content.as_bytes());
        let bad = read_file(&folder, "bad.txt");
        assert!(!bad.status.success());
        assert!(bad.stdout.is_empty());
        assert!(downloads.load(Relaxed) >= 2);
        let _ = finish.send(());
    });
    let run = tokio::time::timeout(
        Duration::from_secs(50),
        run_view(profile, graph, "d".into(), None, async {
            let _ = finished.await;
            Ok(())
        }),
    )
    .await;
    let got = user.await;
    if provider::registration(&view_path).is_some() {
        provider::unregister(&view_path).unwrap();
    }
    server.abort();
    run.unwrap().unwrap();
    got.unwrap();
}

fn cmd(path: &Path, command: &[&str]) -> std::process::Output {
    let mut process = std::process::Command::new("cmd.exe");
    process.args(["/d", "/c"]).args(command);
    command_output(path, process)
}

fn read_file(path: &Path, name: &str) -> std::process::Output {
    let mut process = std::process::Command::new("powershell.exe");
    process.args(["-NoProfile", "-NonInteractive", "-Command"]).arg(format!(
        "$ErrorActionPreference = 'Stop'; $bytes = [IO.File]::ReadAllBytes([IO.Path]::Combine($PWD.Path, '{name}')); [Console]::OpenStandardOutput().Write($bytes, 0, $bytes.Length)"
    ));
    command_output(path, process)
}

fn command_output(path: &Path, mut process: std::process::Command) -> std::process::Output {
    use std::process::Stdio;

    let mut child = process.current_dir(path).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let started = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() >= Duration::from_secs(12) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the fixture process timed out: {process:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

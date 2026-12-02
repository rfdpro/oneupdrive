//! Native Cloud Files tests on freshly created, owned temporary roots.
#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oneup_cfapi::provider::{self, Fetch, FetchPlaceholders, NewPlaceholder, Provider};

const ROOT_IDENTITY: &[u8] = b"population test root";

struct Serve(Sender<FetchPlaceholders>);

impl Provider for Serve {
    fn fetch_data(&self, fetch: Fetch) {
        fetch.fail(provider::NOT_IN_SYNC);
    }

    fn fetch_placeholders(&self, request: FetchPlaceholders) {
        let _ = self.0.send(request);
    }
}

struct Root {
    path: PathBuf,
    connection: Option<provider::Connection>,
    registered: bool,
}

impl Root {
    fn new(tag: &str) -> Self {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("oneup-population-{tag}-{}-{time}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self { path, connection: None, registered: false }
    }

    fn connect(&mut self) -> Receiver<FetchPlaceholders> {
        provider::register_on_demand(&self.path, ROOT_IDENTITY).unwrap();
        self.registered = true;
        let (send, receive) = mpsc::channel();
        self.connection = Some(provider::connect_with_population(&self.path, Arc::new(Serve(send))).unwrap());
        receive
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        self.connection.take();
        if !self.registered || provider::unregister(&self.path).is_ok() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

struct Listing(Option<Child>);

impl Listing {
    fn finish(mut self, mut between_checks: impl FnMut()) -> Output {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if self.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                return self.0.take().unwrap().wait_with_output().unwrap();
            }
            assert!(Instant::now() < deadline, "directory query timed out");
            between_checks();
        }
    }

    fn output(self) -> Output {
        self.finish(|| std::thread::sleep(Duration::from_millis(20)))
    }

    fn refused(self, receive: &Receiver<FetchPlaceholders>) {
        // cmd can make another directory query after the first one fails.
        let output = self.finish(|| {
            if let Ok(request) = receive.recv_timeout(Duration::from_millis(20)) {
                drop(request);
            }
        });
        assert!(!output.status.success(), "{output:?}");
    }
}

impl Drop for Listing {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn list(path: &Path) -> Listing {
    // A separate executable triggers Cloud Files callbacks as Explorer does.
    let child = Command::new("cmd")
        .args(["/D", "/C", "dir", "/b"])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    Listing(Some(child))
}

fn listed(listing: Listing) -> String {
    let output = listing.output();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn request(receive: &Receiver<FetchPlaceholders>) -> FetchPlaceholders {
    receive.recv_timeout(Duration::from_secs(5)).unwrap()
}

fn item<'a>(name: &'a str, identity: &'a [u8], folder: bool) -> NewPlaceholder<'a> {
    NewPlaceholder { name, identity, size: 0, modified: 133_000_000_000_000_000, folder }
}

#[test]
fn first_listing_populates_only_that_directory() {
    let mut root = Root::new("tree");
    assert_eq!(provider::registration_checked(&root.path).unwrap(), None);
    assert!(provider::registration_checked(&root.path.join("missing")).is_err());
    let receive = root.connect();
    assert_eq!(
        provider::registration_checked(&root.path).unwrap(),
        Some((provider::PROVIDER_NAME.into(), ROOT_IDENTITY.to_vec()))
    );

    let listing = list(&root.path);
    let mut req = request(&receive);
    assert!(req.is_root());
    assert!(req.identity.is_empty());
    assert_eq!(req.sync_root_identity, ROOT_IDENTITY);
    let root_id = req.file_id;
    assert!(req.transfer(&[item("..\\escape", b"bad", false)], 1, true).is_err());
    req.transfer(&[item("docs", b"docs", true)], 2, false).unwrap();
    req.transfer(&[item("root.txt", b"root file", false)], 2, true).unwrap();
    assert!(req.transfer(&[], 2, true).is_err());
    let listing = listed(listing);
    assert!(listing.lines().any(|name| name == "docs"));
    assert!(listing.lines().any(|name| name == "root.txt"));
    assert_eq!(listed(list(&root.path)), listing);
    assert!(receive.try_recv().is_err());

    let docs = root.path.join("docs");
    let listing = list(&docs);
    let mut req = request(&receive);
    assert!(!req.is_root());
    assert_eq!(req.sync_root_file_id, root_id);
    assert_eq!(req.identity, b"docs");
    assert_eq!(req.sync_root_identity, ROOT_IDENTITY);
    req.transfer(&[item("empty", b"empty", true)], 1, true).unwrap();
    assert_eq!(listed(listing).trim(), "empty");
    assert_eq!(provider::registration_checked(&docs).unwrap().unwrap().1, ROOT_IDENTITY);

    let empty = list(&docs.join("empty"));
    let mut req = request(&receive);
    assert_eq!(req.identity, b"empty");
    req.transfer(&[], 0, true).unwrap();
    let output = empty.output();
    assert!(output.stdout.is_empty(), "{output:?}");
    let output = list(&docs.join("empty")).output();
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(receive.try_recv().is_err());
}

#[test]
fn interrupted_population_preserves_files_and_can_be_retried() {
    let mut root = Root::new("retry");
    let local = root.path.join("local.txt");
    fs::write(&local, b"existing local content").unwrap();
    let receive = root.connect();

    let listing = list(&root.path);
    drop(request(&receive));
    listing.refused(&receive);

    let listing = list(&root.path);
    let mut req = request(&receive);
    req.transfer(&[item("prior.txt", b"prior", false)], 2, false).unwrap();
    let collision = req.transfer(&[item("local.txt", b"collision", false)], 2, true);
    assert!(collision.unwrap_err().is_exists());
    listing.refused(&receive);
    assert_eq!(fs::read(&local).unwrap(), b"existing local content");

    let listing = list(&root.path);
    let mut req = request(&receive);
    let collision = req.transfer(&[item("prior.txt", b"replacement", false)], 1, true);
    assert!(collision.unwrap_err().is_exists());
    listing.refused(&receive);
    let info = provider::info(&provider::open(&root.path.join("prior.txt")).unwrap()).unwrap().unwrap();
    assert_eq!(info.identity, b"prior");

    let listing = list(&root.path);
    let mut req = request(&receive);
    req.transfer(&[item("next.txt", b"next", false)], 1, true).unwrap();
    let listing = listed(listing);
    for name in ["local.txt", "prior.txt", "next.txt"] {
        assert!(listing.lines().any(|found| found == name), "{listing}");
    }
    assert_eq!(fs::read(&local).unwrap(), b"existing local content");
}

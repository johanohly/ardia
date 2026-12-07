#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    macos::run();
    println!("plugin_page_files: ok");
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use ardia_app::plugins::page_view::{
        MAX_QUEUED_PAGE_FILES, PageSource, SchemeHandler, scheme_handler,
    };
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, class, define_class, msg_send};
    use objc2_foundation::{
        NSData, NSError, NSHTTPURLResponse, NSString, NSURL, NSURLRequest, NSURLResponse,
    };
    use objc2_web_kit::{WKURLSchemeTask, WKWebView};

    #[derive(Default)]
    pub struct Seen {
        status: Option<isize>,
        body: Vec<u8>,
        finished: bool,
    }

    pub struct TaskIvars {
        request: Retained<NSURLRequest>,
        seen: RefCell<Seen>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "ArdiaTestPluginSchemeTask"]
        #[ivars = TaskIvars]
        pub struct RecordingTask;

        unsafe impl NSObjectProtocol for RecordingTask {}

        unsafe impl WKURLSchemeTask for RecordingTask {
            #[unsafe(method_id(request))]
            fn request(&self) -> Retained<NSURLRequest> {
                self.ivars().request.clone()
            }

            #[unsafe(method(didReceiveResponse:))]
            fn did_receive_response(&self, response: &NSURLResponse) {
                let status = response
                    .downcast_ref::<NSHTTPURLResponse>()
                    .map(|http| http.statusCode());
                self.ivars().seen.borrow_mut().status = status;
            }

            #[unsafe(method(didReceiveData:))]
            fn did_receive_data(&self, data: &NSData) {
                self.ivars()
                    .seen
                    .borrow_mut()
                    .body
                    .extend_from_slice(&data.to_vec());
            }

            #[unsafe(method(didFinish))]
            fn did_finish(&self) {
                self.ivars().seen.borrow_mut().finished = true;
            }

            #[unsafe(method(didFailWithError:))]
            fn did_fail(&self, _error: &NSError) {
                self.ivars().seen.borrow_mut().finished = true;
            }
        }
    );

    fn pump(slice: Duration) {
        unsafe {
            let run_loop: *mut AnyObject = msg_send![class!(NSRunLoop), currentRunLoop];
            let until: *mut AnyObject =
                msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: slice.as_secs_f64()];
            let _: () = msg_send![run_loop, runUntilDate: until];
        }
    }

    fn task(mtm: MainThreadMarker, url: &str) -> Retained<RecordingTask> {
        let url = NSURL::URLWithString(&NSString::from_str(url)).expect("a URL");
        let this = RecordingTask::alloc(mtm).set_ivars(TaskIvars {
            request: NSURLRequest::requestWithURL(&url),
            seen: RefCell::new(Seen::default()),
        });
        unsafe { msg_send![super(this), init] }
    }

    struct Fixture {
        mtm: MainThreadMarker,
        web: Retained<WKWebView>,
        handler: Retained<SchemeHandler>,
    }

    impl Fixture {
        fn start(&self, path: &str) -> Retained<RecordingTask> {
            let task = task(self.mtm, &format!("ardia-plugin://notes/{path}"));
            let as_task = ProtocolObject::<dyn WKURLSchemeTask>::from_ref(&*task);
            let _: () = unsafe {
                msg_send![&*self.handler, webView: &*self.web, startURLSchemeTask: as_task]
            };
            task
        }

        fn get(&self, path: &str) -> (Option<isize>, Vec<u8>) {
            let task = self.start(path);
            let deadline = Instant::now() + Duration::from_secs(10);
            while !task.ivars().seen.borrow().finished && Instant::now() < deadline {
                pump(Duration::from_millis(5));
            }
            let seen = task.ivars().seen.borrow();
            assert!(seen.finished, "{path}: the handler answered");
            (seen.status, seen.body.clone())
        }

        fn stopped_before_the_answer(&self, path: &str) -> bool {
            let task = self.start(path);
            let as_task = ProtocolObject::<dyn WKURLSchemeTask>::from_ref(&*task);
            let _: () = unsafe {
                msg_send![&*self.handler, webView: &*self.web, stopURLSchemeTask: as_task]
            };
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                pump(Duration::from_millis(5));
            }
            let seen = task.ivars().seen.borrow();
            !seen.finished && seen.status.is_none()
        }
    }

    fn approved(root: &Path) -> (PathBuf, PageSource) {
        let folder = root.join("notes");
        std::fs::create_dir_all(folder.join("lib")).unwrap();
        let manifest = r#"{"manifest":2,"name":"notes","title":"Notes"}"#;
        std::fs::write(folder.join("plugin.json"), manifest).unwrap();
        std::fs::write(folder.join("index.html"), "<p>hi</p>").unwrap();
        std::fs::write(folder.join("lib/app.js"), "1").unwrap();
        let id = ardia_app::plugins::folders::folder_id(&folder).unwrap();
        let approved = ardia_app::plugins::records::approval_hash(manifest, &id);
        let source = PageSource::bind(&folder, &id, &id, &approved).unwrap();
        (folder, source)
    }

    fn tar_entry(out: &mut Vec<u8>, path: &str, body: &[u8], mode: u32, kind: u8) {
        let mut raw = [0u8; 512];
        raw[..path.len()].copy_from_slice(path.as_bytes());
        let mut octal = |range: std::ops::Range<usize>, value: u64| {
            let text = format!("{value:0width$o}", width = range.len() - 1);
            raw[range.start..range.start + text.len()].copy_from_slice(text.as_bytes());
        };
        octal(100..108, u64::from(mode));
        octal(108..116, 0);
        octal(116..124, 0);
        octal(124..136, body.len() as u64);
        octal(136..148, 0);
        raw[156] = kind;
        raw[257..263].copy_from_slice(b"ustar\0");
        raw[263..265].copy_from_slice(b"00");
        raw[148..156].copy_from_slice(b"        ");
        let sum: u64 = raw.iter().map(|b| u64::from(*b)).sum();
        raw[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&raw);
        out.extend_from_slice(body);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }

    const OFFICIAL_MANIFEST: &str = r#"{"manifest":2,"name":"notes","title":"Notes","description":"Notes.","version":"1.0.0","official":true}"#;

    fn official_archive() -> Vec<u8> {
        use std::io::Write;
        let mut tar = Vec::new();
        tar_entry(&mut tar, "notes/", b"", 0o755, b'5');
        tar_entry(
            &mut tar,
            "notes/plugin.json",
            OFFICIAL_MANIFEST.as_bytes(),
            0o644,
            b'0',
        );
        tar_entry(&mut tar, "notes/index.html", b"<p>hi</p>", 0o644, b'0');
        tar.extend_from_slice(&[0u8; 1024]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar).unwrap();
        encoder.finish().unwrap()
    }

    fn official(root: &Path) -> (PathBuf, PageSource) {
        use ardia_app::plugins::official::{Store, folder_id, verify_and_publish};
        use sha2::Digest;
        let archive = official_archive();
        let sha: String = sha2::Sha256::digest(&archive)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let entry = ardia_app::plugins::folders::PinEntry {
            name: "notes".into(),
            title: "Notes".into(),
            icon: "note".into(),
            version: "1.0.0".into(),
            sha256: sha.clone(),
            trusted: Vec::new(),
            preselected: false,
            blurb: "Notes.".into(),
            file: Some("notes.tar.gz".into()),
            url: Some("https://example.invalid/notes.tar.gz".into()),
            reserved_programs: Vec::new(),
            example: None,
            legacy_install: None,
            v3: false,
        };
        let store = Store::new(root.join("OfficialPlugins"));
        let scratch = store.make_scratch("notes", ".fetch-").unwrap();
        let downloaded = scratch.join("notes.tar.gz");
        std::fs::write(&downloaded, &archive).unwrap();
        let fetched = verify_and_publish(
            &entry,
            std::slice::from_ref(&entry),
            &downloaded,
            &scratch,
            &store,
        )
        .unwrap();
        let id = folder_id(&sha);
        let identity = ardia_app::plugins::folders::folder_identity(&fetched.copy).unwrap();
        let approved = ardia_app::plugins::records::approval_hash(OFFICIAL_MANIFEST, &id);
        let source = PageSource::bind(&fetched.copy, &identity, &id, &approved).unwrap();
        (fetched.copy, source)
    }

    fn rewrite_keeping_stats(copy: &Path, relative: &str, body: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        let file = copy.join(relative);
        let before = std::fs::metadata(&file).unwrap();
        assert_eq!(before.len(), body.len() as u64);
        std::fs::set_permissions(copy, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&file, body).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(before.accessed().unwrap())
                    .set_modified(before.modified().unwrap()),
            )
            .unwrap();
        assert!(ardia_app::plugins::official::seal(copy));
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!(
            (after.len(), after.modified().unwrap()),
            (before.len(), before.modified().unwrap())
        );
    }

    fn official_pages(mtm: MainThreadMarker, web: &Retained<WKWebView>, root: &Path) {
        let (copy, source) = official(root);
        let fixture = Fixture {
            mtm,
            web: web.clone(),
            handler: scheme_handler(mtm, "notes", source, true),
        };
        assert_eq!(
            fixture.get("index.html"),
            (Some(200), b"<p>hi</p>".to_vec())
        );
        assert_eq!(fixture.get("missing.js").0, Some(404));
        rewrite_keeping_stats(&copy, "index.html", b"<p>no</p>");
        assert_eq!(
            fixture.get("index.html").0,
            Some(403),
            "an official page file rewritten with its size and time kept"
        );
        assert_eq!(
            fixture.get("plugin.json"),
            (Some(200), OFFICIAL_MANIFEST.as_bytes().to_vec()),
            "files that still match the download keep being served"
        );
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(copy.join("planted.js"), b"1").unwrap();
        assert!(ardia_app::plugins::official::seal(&copy));
        assert_eq!(
            fixture.get("planted.js").0,
            Some(403),
            "a file the download doesn't have"
        );
    }

    pub fn run() {
        let mtm = MainThreadMarker::new().expect("runs on the main thread");
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (folder, source) = approved(&root);
        let web = unsafe {
            WKWebView::initWithFrame_configuration(
                WKWebView::alloc(mtm),
                objc2_foundation::NSRect::ZERO,
                &objc2_web_kit::WKWebViewConfiguration::new(mtm),
            )
        };
        let fixture = Fixture {
            mtm,
            web,
            handler: scheme_handler(mtm, "notes", source, true),
        };

        assert_eq!(
            fixture.get("index.html"),
            (Some(200), b"<p>hi</p>".to_vec())
        );
        assert_eq!(fixture.get("lib/app.js"), (Some(200), b"1".to_vec()));
        assert_eq!(fixture.get("missing.js").0, Some(404));

        let over = std::fs::File::create(folder.join("over.bin")).unwrap();
        over.set_len((10 << 20) + 1).unwrap();
        assert_eq!(fixture.get("over.bin").0, Some(404), "an asset over 10 MiB");

        std::os::unix::fs::symlink(folder.join("index.html"), folder.join("alias.html")).unwrap();
        assert_eq!(fixture.get("alias.html").0, Some(404), "a symlinked file");
        std::os::unix::fs::symlink(folder.join("lib"), folder.join("linked")).unwrap();
        assert_eq!(
            fixture.get("linked/app.js").0,
            Some(404),
            "a symlinked folder"
        );

        let fifo = std::ffi::CString::new(folder.join("pipe.js").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(fixture.get("pipe.js").0, Some(404), "a FIFO");

        assert!(
            fixture.stopped_before_the_answer("index.html"),
            "a stopped task gets no answer"
        );

        let waiting: Vec<Retained<RecordingTask>> = (0..MAX_QUEUED_PAGE_FILES)
            .map(|_| fixture.start("index.html"))
            .collect();
        std::thread::sleep(Duration::from_millis(1500));
        let over = fixture.start("index.html");
        assert_eq!(
            over.ivars().seen.borrow().status,
            Some(503),
            "a page file past the in-flight bound is refused while finished bodies wait for the main thread"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while waiting.iter().any(|t| !t.ivars().seen.borrow().finished) && Instant::now() < deadline
        {
            pump(Duration::from_millis(5));
        }
        for task in &waiting {
            let seen = task.ivars().seen.borrow();
            assert_eq!(
                (seen.status, seen.body.as_slice()),
                (Some(200), b"<p>hi</p>".as_slice())
            );
        }
        assert_eq!(
            fixture.get("index.html").0,
            Some(200),
            "the bound frees once the waiting answers are delivered"
        );

        let manifest = std::fs::read(folder.join("plugin.json")).unwrap();
        std::fs::rename(&folder, root.join("moved")).unwrap();
        std::fs::create_dir_all(folder.join("lib")).unwrap();
        std::fs::write(folder.join("plugin.json"), manifest).unwrap();
        std::fs::write(folder.join("index.html"), "<p>swapped</p>").unwrap();
        assert_eq!(
            fixture.get("index.html").0,
            Some(404),
            "a folder replaced after approval"
        );

        official_pages(mtm, &fixture.web, &root.join("official"));
    }
}

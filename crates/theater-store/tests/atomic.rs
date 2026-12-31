// A file in the store is whole or not there: a reader never sees one part-written, and one cut
// short before writes were atomic is replaced when its content is stored again.
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use theater_store::{ContentRef, ContentStore, HashAlg, Label};

struct Tmp(PathBuf);
impl Tmp {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "theater-store-atomic-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn store(&self) -> ContentStore {
        ContentStore::from_id_with_base_path("s", self.0.clone())
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().unwrap()
}

fn content(i: u32) -> Vec<u8> {
    i.to_le_bytes().repeat(64 * 1024)
}

/// Runs `write` while another thread reads each content's file as soon as it is there
fn race_reader(store: &ContentStore, count: u32, write: impl FnOnce()) {
    let base = store.base_path();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let reader = s.spawn(|| {
            for i in 0..count {
                let want = content(i);
                let path = ContentRef::from_content_with(HashAlg::Sha256, &want).to_path(&base);
                let got = loop {
                    let last = done.load(Ordering::SeqCst);
                    match std::fs::read(&path) {
                        Ok(got) => break got,
                        Err(e) if last => panic!("content {i} was never stored: {e}"),
                        Err(_) => std::hint::spin_loop(),
                    }
                };
                assert!(
                    got == want,
                    "content {i}: read {} of {} bytes",
                    got.len(),
                    want.len()
                );
            }
        });
        write();
        done.store(true, Ordering::SeqCst);
        if let Err(panic) = reader.join() {
            std::panic::resume_unwind(panic);
        }
    });
}

#[test]
fn a_reader_never_sees_part_of_a_store() {
    let t = Tmp::new("race");
    let store = t.store();
    race_reader(&store, 200, || {
        rt().block_on(async {
            for i in 0..200 {
                store.store(content(i)).await;
            }
        })
    });
}

#[test]
fn a_reader_never_sees_part_of_a_store_sync() {
    let t = Tmp::new("race-sync");
    let store = t.store();
    race_reader(&store, 200, || {
        for i in 0..200 {
            store.store_sync(content(i)).unwrap();
        }
    });
}

// What failed in CI: no second reader or writer, only a store and then a get.
#[test]
fn what_was_stored_reads_back() {
    let t = Tmp::new("read-back");
    let store = t.store();
    rt().block_on(async {
        for i in 0..200 {
            let r = store.store(content(i)).await;
            let got = store.get(&r).await.unwrap();
            assert!(got == content(i), "content {i}: read {} bytes", got.len());
        }
    });
}

#[test]
fn a_label_being_moved_always_reads() {
    let t = Tmp::new("label");
    let store = t.store();
    let label = Label::from_str("a/b");
    rt().block_on(async {
        let one = store.store(b"one".to_vec()).await;
        let two = store.store(b"two".to_vec()).await;
        store.label(&label, &one).await.unwrap();

        let writer = tokio::spawn({
            let (store, label, one, two) = (store.clone(), label.clone(), one.clone(), two.clone());
            async move {
                for _ in 0..1000 {
                    store.label(&label, &two).await.unwrap();
                    store.label(&label, &one).await.unwrap();
                }
            }
        });
        while !writer.is_finished() {
            let got = store.get_by_label(&label).await.unwrap();
            assert!(
                got.as_ref() == Some(&one) || got.as_ref() == Some(&two),
                "read {got:?}"
            );
            // nor does a file on its way in show up as a label
            assert_eq!(store.list_labels().await.unwrap(), ["a/b"]);
        }
        writer.await.unwrap();
    });
}

#[test]
fn storing_again_repairs_a_file_cut_short() {
    let t = Tmp::new("repair");
    let store = t.store();
    let r = store.store_sync(b"hello".to_vec()).unwrap();
    let path = r.to_path(&store.base_path());

    std::fs::write(&path, b"he").unwrap();
    store.store_sync(b"hello".to_vec()).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"hello");

    std::fs::write(&path, b"").unwrap();
    rt().block_on(store.store(b"hello".to_vec()));
    assert_eq!(std::fs::read(&path).unwrap(), b"hello");
}

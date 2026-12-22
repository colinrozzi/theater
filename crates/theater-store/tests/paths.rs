// Refs, labels and store ids come from actors and become paths: none may reach outside its store.
use std::path::{Path, PathBuf};
use theater_store::{
    check_content_ref, check_label, check_store_id, ContentRef, ContentStore, Label,
};

struct Tmp(PathBuf);
impl Tmp {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("theater-store-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("outside")).unwrap();
        std::fs::write(p.join("outside/secret"), b"top secret").unwrap();
        Tmp(p)
    }
    fn store(&self) -> ContentStore {
        ContentStore::from_id_with_base_path("mine", self.0.join("stores"))
    }
    fn outside(&self, name: &str) -> PathBuf {
        self.0.join("outside").join(name)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn s(p: &Path) -> String {
    p.to_string_lossy().to_string()
}

#[test]
fn checks() {
    assert!(check_content_ref(&"a".repeat(40)).is_ok());
    for bad in [
        "",
        "abc",
        &"A".repeat(40),
        &"a".repeat(41),
        "/etc/passwd",
        "../../x",
        &format!("{}/", "a".repeat(39)),
    ] {
        assert!(check_content_ref(bad).is_err(), "ref {:?}", bad);
    }
    for good in ["x", "a/b", "chain/head", "v1.2_x-y", "a/b/c/d"] {
        assert!(check_label(good).is_ok(), "label {:?}", good);
    }
    for bad in [
        "", "/abs", "a/../b", "..", ".", "a//b", "a/", "./a", "a\\b", "a\0b",
    ] {
        assert!(check_label(bad).is_err(), "label {:?}", bad);
    }
    for good in ["mine", "7f0c3b2e-1d2a-4f5e-9a8b-0c1d2e3f4a5b", "a.b_c-d"] {
        assert!(check_store_id(good).is_ok(), "store id {:?}", good);
    }
    for bad in ["", ".", "..", "/abs", "a/b", "../x", &"a".repeat(129)] {
        assert!(check_store_id(bad).is_err(), "store id {:?}", bad);
    }
}

#[test]
fn a_ref_reads_nothing_outside() {
    let t = Tmp::new("ref");
    let store = t.store();
    rt().block_on(async {
        for r in [
            s(&t.outside("secret")),
            "../../../outside/secret".to_string(),
        ] {
            let got = store.get(&ContentRef::new(r.clone())).await;
            assert!(
                got.is_err(),
                "get({:?}) read {:?}",
                r,
                got.ok().map(|b| String::from_utf8_lossy(&b).to_string())
            );
            assert!(!store.exists(&ContentRef::new(r)).await);
        }
    });
}

#[test]
fn a_label_writes_and_removes_nothing_outside() {
    let t = Tmp::new("label");
    let store = t.store();
    rt().block_on(async {
        let planted = t.outside("planted");
        assert!(store
            .store_at_label(&Label::new(s(&planted)), b"x".to_vec())
            .await
            .is_err());
        assert!(!planted.exists(), "store_at_label wrote outside the store");

        let r = store.store(b"y".to_vec()).await;
        assert!(store
            .label(&Label::new("../../../outside/planted2".into()), &r)
            .await
            .is_err());
        assert!(!t.outside("planted2").exists());

        assert!(store
            .remove_label(&Label::new(s(&t.outside("secret"))))
            .await
            .is_err());
        assert!(
            t.outside("secret").exists(),
            "remove_label deleted a file outside the store"
        );
    });
}

#[test]
fn a_store_id_stays_under_the_base() {
    let t = Tmp::new("id");
    rt().block_on(async {
        for id in [s(&t.0.join("outside")), "../outside".to_string()] {
            let store = ContentStore::from_id_with_base_path(&id, t.0.join("stores"));
            assert!(store.checked_base_path().is_err());
            assert!(store
                .get_content_by_label(&Label::new("secret".into()))
                .await
                .is_err());
            assert!(store.list_all_content().await.is_err());
        }
    });
}

#[test]
fn ordinary_use_still_works() {
    let t = Tmp::new("ok");
    let store = t.store();
    rt().block_on(async {
        let r = store.store(b"hello".to_vec()).await;
        assert_eq!(store.get(&r).await.unwrap(), b"hello");
        assert!(store.exists(&r).await);

        store
            .label(&Label::new("chain/head".into()), &r)
            .await
            .unwrap();
        store
            .store_at_label(&Label::new("plain".into()), b"other".to_vec())
            .await
            .unwrap();
        assert_eq!(
            store
                .get_by_label(&Label::new("chain/head".into()))
                .await
                .unwrap(),
            Some(r.clone())
        );

        let mut labels = store.list_labels().await.unwrap();
        labels.sort();
        assert_eq!(labels, vec!["chain/head".to_string(), "plain".to_string()]);
        assert_eq!(store.list_all_content().await.unwrap().len(), 2);
        assert_eq!(store.calculate_total_size().await.unwrap(), 10);

        store
            .remove_label(&Label::new("chain/head".into()))
            .await
            .unwrap();
        assert_eq!(
            store
                .get_by_label(&Label::new("chain/head".into()))
                .await
                .unwrap(),
            None
        );
    });
}

// Refs say which hash made them; a new store makes sha256 refs, a store that holds SHA-1 content
// keeps making SHA-1 ones, and every store reads both.
use std::path::PathBuf;
use theater_store::{check_content_ref, ContentRef, ContentStore, HashAlg, Label};

struct Tmp(PathBuf);
impl Tmp {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "theater-store-hash-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn store(&self, id: &str) -> ContentStore {
        ContentStore::from_id_with_base_path(id, self.0.clone())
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

// sha256("hello"), and sha1("hello")
const SHA256_HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
const SHA1_HELLO: &str = "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d";

#[test]
fn refs_say_their_hash() {
    assert_eq!(
        ContentRef::from_content_with(HashAlg::Sha256, b"hello").hash(),
        format!("sha256:{}", SHA256_HELLO)
    );
    assert_eq!(
        ContentRef::from_content_with(HashAlg::Sha1, b"hello").hash(),
        SHA1_HELLO
    );
    // the chain's refs are unchanged
    assert_eq!(ContentRef::from_content(b"hello").hash(), SHA1_HELLO);
    assert_eq!(
        ContentRef::new(format!("sha256:{}", SHA256_HELLO)).alg(),
        Some(HashAlg::Sha256)
    );
    assert_eq!(
        ContentRef::new(SHA1_HELLO.into()).alg(),
        Some(HashAlg::Sha1)
    );

    assert!(check_content_ref(&format!("sha256:{}", SHA256_HELLO)).is_ok());
    for bad in [
        "sha256:".to_string(),
        format!("sha256:{}", &SHA256_HELLO[..63]),
        format!("sha256:{}", SHA256_HELLO.to_uppercase()),
        format!("sha256:../{}", &SHA256_HELLO[..61]),
        format!("sha1:{}", SHA1_HELLO),
        format!("SHA256:{}", SHA256_HELLO),
        SHA256_HELLO.to_string(), // 64 bare hex is no ref: sha256 says so
    ] {
        assert!(check_content_ref(&bad).is_err(), "{:?}", bad);
    }
}

#[test]
fn a_new_store_makes_sha256_refs() {
    let t = Tmp::new("new");
    let store = t.store("fresh");
    rt().block_on(async {
        let r = store.store(b"hello".to_vec()).await;
        assert_eq!(r.hash(), format!("sha256:{}", SHA256_HELLO));
        assert_eq!(store.get(&r).await.unwrap(), b"hello");
        assert!(t.0.join("fresh/data/sha256").join(SHA256_HELLO).is_file());
        assert_eq!(
            std::fs::read_to_string(t.0.join("fresh/hash")).unwrap(),
            "sha256"
        );

        let l = store
            .store_at_label(&Label::new("x".into()), b"bye".to_vec())
            .await
            .unwrap();
        assert_eq!(l.alg(), Some(HashAlg::Sha256));
        assert_eq!(
            store.get_by_label(&Label::new("x".into())).await.unwrap(),
            Some(l)
        );

        let mut refs: Vec<String> = store
            .list_all_content()
            .await
            .unwrap()
            .iter()
            .map(|r| r.hash().to_string())
            .collect();
        refs.sort();
        assert_eq!(refs.len(), 2);
        assert!(refs.iter().all(|r| r.starts_with("sha256:")));
        assert_eq!(store.calculate_total_size().await.unwrap(), 8);
    });
}

#[test]
fn a_store_with_sha1_content_stays_sha1_and_reads_both() {
    let t = Tmp::new("old");
    // a store from before: SHA-1 content in data/, a label to it, no hash file
    let old = t.0.join("old");
    std::fs::create_dir_all(old.join("data")).unwrap();
    std::fs::create_dir_all(old.join("labels")).unwrap();
    std::fs::write(old.join("data").join(SHA1_HELLO), b"hello").unwrap();
    std::fs::write(old.join("labels/greeting"), SHA1_HELLO).unwrap();
    let store = t.store("old");
    rt().block_on(async {
        assert_eq!(
            store
                .get_content_by_label(&Label::new("greeting".into()))
                .await
                .unwrap(),
            Some(b"hello".to_vec())
        );

        let r = store.store(b"more".to_vec()).await;
        assert_eq!(
            r.alg(),
            Some(HashAlg::Sha1),
            "a store holding SHA-1 content changed hash on its own"
        );
        assert_eq!(std::fs::read_to_string(old.join("hash")).unwrap(), "sha1");

        // a sha256 ref still reads, from a store that holds one
        let sha256_ref = ContentRef::from_content_with(HashAlg::Sha256, b"hello");
        sha256_ref.store_content(&old, b"hello").await.unwrap();
        assert_eq!(store.get(&sha256_ref).await.unwrap(), b"hello");
        assert_eq!(store.list_all_content().await.unwrap().len(), 3);
    });
}

#[test]
fn the_sync_path_agrees() {
    let t = Tmp::new("sync");
    let store = t.store("s");
    let r = store.store_sync(b"hello".to_vec()).unwrap();
    assert_eq!(r.hash(), format!("sha256:{}", SHA256_HELLO));
    assert_eq!(
        std::fs::read_to_string(t.0.join("s/hash")).unwrap(),
        "sha256"
    );
}

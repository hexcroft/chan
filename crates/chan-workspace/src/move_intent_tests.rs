use super::*;
use crate::error::ChanError;
use crate::library::Library;
use crate::sidecar_store::stages::{self, Stage};
use std::io;
use std::sync::Mutex;

// The records below are literal bytes made by a generator that shares no
// code with the encoder: each is what a correct encoder must write.

/// An open record of one file's move on ext4, its one source a dirty document.
const OPEN_FILE: &str = r#"{"format":1,"intent_id":"000102030405060708090a0b0c0d0e0f","order":"13","src":"notes/a.md","dst":"archive/a.md","kind":"file","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"131080"},"dst":{"dev":"2049","id":"131090"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000007","probe_leaf":".chan-write-new-1f-0000000000000008","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"}],"files":[],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"44c85bc0673f014c5b897c3da6bd9d0202c67305ce16996fa5f98aa0911bb4c3"}"#;

/// A held envelope over that record: one private name owed, no path.
const HELD_DEBT: &str = r#"{"format":1,"open":{"format":1,"intent_id":"000102030405060708090a0b0c0d0e0f","order":"13","src":"notes/a.md","dst":"archive/a.md","kind":"file","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"131080"},"dst":{"dev":"2049","id":"131090"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000007","probe_leaf":".chan-write-new-1f-0000000000000008","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"}],"files":[],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"44c85bc0673f014c5b897c3da6bd9d0202c67305ce16996fa5f98aa0911bb4c3"},"private_pending":[{"path":"notes/.chan-write-new-1f-0000000000000007","role":"private_leaf","witness":null}],"paths":[],"sha256":"2b05992e80d41bba40016be539281c86561ad58de049b6656868191734d1d727"}"#;

/// An open record of a folder's move on ext4: a document and a drawing, every kind of store part.
const OPEN_EXT4: &str = r#"{"format":1,"intent_id":"101112131415161718191a1b1c1d1e1f","order":"14","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131072","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"2"},"dst":{"dev":"2049","id":"2"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000009","probe_leaf":".chan-write-new-1f-000000000000000a","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":"2049","id":"131074","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"}],"files":[{"path":"notes/a.md","new_path":"archive/a.md","part":"lineage","before":{"len":"61","sha256":"bb1420d3a3ebb7082782253989d957b73188ce5ad250c9e1234bdb780d11e12a"},"after":{"len":"63","sha256":"082f0aafe452fd4c8666805f7fb2c0045e2d4f47d2a1e5a376bd1e246f897e74"},"old_token":null},{"path":"notes/a.md","new_path":"archive/a.md","part":"tail","before":{"len":"5","sha256":"72ff6b02949dad95006c343e3db3150090d3afb49f6bbdb92fdc17607997a85c"},"after":{"len":"5","sha256":"72ff6b02949dad95006c343e3db3150090d3afb49f6bbdb92fdc17607997a85c"},"old_token":null},{"path":"notes/a.md","new_path":"archive/a.md","part":"document","before":{"len":"38","sha256":"3a7848ccf9b880e1c0cde3ef9d476d298487b7bb4aefb139efa3e6b2b0e4c019"},"after":{"len":"40","sha256":"98ab54c65ff74a971fdec3ef6593864e8cd59c1f6e2ff6bb27e02ea74b31b7d7"},"old_token":"\"notes/a.md\""},{"path":"notes/a.md","new_path":"archive/a.md","part":"journal","before":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"after":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"old_token":null},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","part":"scene","before":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"after":{"len":"45","sha256":"583e3a11dbea971e1ab85728ea3608f43ae16cbcdb90f4622c7f43d082b80307"},"old_token":"\"notes/b.excalidraw\""}],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"eca63d01233c525b50737e147b5cc4404e7a73bbe9faba61dd5ba148977ee6c3"}"#;

/// The same on btrfs, a subvolume recorded, its private name witnessed and its parts installed.
const OPEN_BTRFS: &str = r#"{"format":1,"intent_id":"202122232425262728292a2b2c2d2e2f","order":"15","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"btrfs","root_dev":"38","root_ino":"256","dev":"38","ino":"257","volume":{"fsid":["3405691582","4277009102"],"uuid":null},"subvol":"256"},"parents":{"src":{"dev":"38","id":"256"},"dst":{"dev":"38","id":"256"}},"case_only":false,"private_leaf":".chan-write-new-2b-0000000000000001","probe_leaf":".chan-write-new-2b-0000000000000002","placeholder":{"dev":"38","id":"300"},"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":{"id":"258","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03","version":"3"}}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"clean","dev":"38","id":"258","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":"38","id":"259","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"}],"files":[{"path":"notes/a.md","new_path":"archive/a.md","part":"document","before":{"len":"38","sha256":"3a7848ccf9b880e1c0cde3ef9d476d298487b7bb4aefb139efa3e6b2b0e4c019"},"after":{"len":"40","sha256":"98ab54c65ff74a971fdec3ef6593864e8cd59c1f6e2ff6bb27e02ea74b31b7d7"},"old_token":"\"notes/a.md\""},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","part":"scene","before":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"after":{"len":"45","sha256":"583e3a11dbea971e1ab85728ea3608f43ae16cbcdb90f4622c7f43d082b80307"},"old_token":"\"notes/b.excalidraw\""}],"installed":true,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"371d41cdbc5d043e69fa1cbd62f1bbe2e34ea98d4d23e152cdd6539e7b26c31c"}"#;

/// A change of a folder's case on apfs: a volume named by its uuid, a spare name, a name beside, and the store's own renames.
const OPEN_APFS: &str = r#"{"format":1,"intent_id":"303132333435363738393a3b3c3d3e3f","order":"16","src":"notes","dst":"Notes","kind":"dir","src_identity":{"fs":"apfs","root_dev":"16777234","root_ino":"2","dev":"16777234","ino":"8650131","volume":{"fsid":null,"uuid":"3f2504e0-4f89-11d3-9a0c-0305e82c3301"},"subvol":null},"parents":{"src":{"dev":"16777234","id":"2"},"dst":{"dev":"16777234","id":"2"}},"case_only":true,"private_leaf":null,"probe_leaf":null,"placeholder":null,"case_spare":{"leaf":".chan-write-new-2a-0000000000000003","witness":{"dev":"16777234","id":"8650200"}},"beside":"notes copy","lineage_tmp":"notes.moving","aliases":[{"from":"lineage/notes","to":"lineage/Notes","tmp":"notes.alias"},{"from":"v1/documents/notes","to":"v1/documents/Notes","tmp":"notes.alias"},{"from":"v1/scenes/notes","to":"v1/scenes/Notes","tmp":"notes.alias"}],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"Notes/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"Notes/a.md","kind":"document","state":"dirty","dev":"16777234","id":"8650132","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"Notes/b.excalidraw","kind":"drawing","state":"clean","dev":"16777234","id":"8650133","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"}],"files":[{"path":"notes/a.md","new_path":"Notes/a.md","part":"lineage","before":{"len":"61","sha256":"bb1420d3a3ebb7082782253989d957b73188ce5ad250c9e1234bdb780d11e12a"},"after":{"len":"61","sha256":"bb1420d3a3ebb7082782253989d957b73188ce5ad250c9e1234bdb780d11e12a"},"old_token":null},{"path":"notes/b.excalidraw","new_path":"Notes/b.excalidraw","part":"scene","before":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"after":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"old_token":"\"notes/b.excalidraw\""}],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"579313b18accc5e56b8f110a31aa3c107a8fb45b22ff16db0d458070e50a7ca4"}"#;

/// The same folder on ntfs: the other shape of identity, every device null and every file id 128 bits.
const OPEN_NTFS: &str = r#"{"format":1,"intent_id":"404142434445464748494a4b4c4d4e4f","order":"17","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"ntfs","volume_guid":"8e1d7f2a-3b4c-4d5e-9f60-718293a4b5c6","serial":"2882400001","root_id":"00000000000000000005000000000005","id":"000000000000000000070000000a11ce"},"parents":{"src":{"dev":null,"id":"00000000000000000005000000000005"},"dst":{"dev":null,"id":"00000000000000000005000000000005"}},"case_only":false,"private_leaf":null,"probe_leaf":null,"placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":null,"id":"000000000000000000080000000b0b01","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":null,"id":"000000000000000000090000000d0d02","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"}],"files":[{"path":"notes/a.md","new_path":"archive/a.md","part":"journal","before":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"after":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"old_token":null},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","part":"scene","before":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"after":{"len":"45","sha256":"583e3a11dbea971e1ab85728ea3608f43ae16cbcdb90f4622c7f43d082b80307"},"old_token":"\"notes/b.excalidraw\""}],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"fb8e2c8a940710a8632df3bb49a8a85e1b025bcbc89fc697bdbbfed54381959f"}"#;

/// A done record: two documents landed, one at a version and one at none, and a drawing.
const DONE: &str = r#"{"format":1,"intent_id":"505152535455565758595a5b5c5d5e5f","order":"12","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131072","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"2"},"dst":{"dev":"2049","id":"2"}},"case_only":false,"private_leaf":null,"probe_leaf":null,"placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":{"id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03","version":"7"}},{"path":"notes/c.md","epoch":"ffeeddccbbaa99887766554433221100","new_path":"archive/c.md","landed":{"id":"131075","len":"12","sha256":"d9a4c6676a62cb3b8ca0b8459ab341837cdba8543316c8574b454ccc24d4c690","version":null}}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"clean","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":"2049","id":"131074","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"},{"path":"notes/c.md","new_path":"archive/c.md","kind":"document","state":"dirty","dev":"2049","id":"131075","len":"12","sha256":"d9a4c6676a62cb3b8ca0b8459ab341837cdba8543316c8574b454ccc24d4c690"}],"files":[],"installed":true,"state":"Done","created_at":"1798400000000","completed_at":"1798400000500","sha256":"9a7e1ee5deb3f43a740609f17f539d88dbd10ecee794a3d8fe5fb975f23c0bb5"}"#;

/// A held envelope over the ext4 folder's record: a witnessed private name owed, and two paths.
const HELD_PATHS: &str = r#"{"format":1,"open":{"format":1,"intent_id":"101112131415161718191a1b1c1d1e1f","order":"14","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131072","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"2"},"dst":{"dev":"2049","id":"2"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000009","probe_leaf":".chan-write-new-1f-000000000000000a","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":"2049","id":"131074","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"}],"files":[{"path":"notes/a.md","new_path":"archive/a.md","part":"lineage","before":{"len":"61","sha256":"bb1420d3a3ebb7082782253989d957b73188ce5ad250c9e1234bdb780d11e12a"},"after":{"len":"63","sha256":"082f0aafe452fd4c8666805f7fb2c0045e2d4f47d2a1e5a376bd1e246f897e74"},"old_token":null},{"path":"notes/a.md","new_path":"archive/a.md","part":"tail","before":{"len":"5","sha256":"72ff6b02949dad95006c343e3db3150090d3afb49f6bbdb92fdc17607997a85c"},"after":{"len":"5","sha256":"72ff6b02949dad95006c343e3db3150090d3afb49f6bbdb92fdc17607997a85c"},"old_token":null},{"path":"notes/a.md","new_path":"archive/a.md","part":"document","before":{"len":"38","sha256":"3a7848ccf9b880e1c0cde3ef9d476d298487b7bb4aefb139efa3e6b2b0e4c019"},"after":{"len":"40","sha256":"98ab54c65ff74a971fdec3ef6593864e8cd59c1f6e2ff6bb27e02ea74b31b7d7"},"old_token":"\"notes/a.md\""},{"path":"notes/a.md","new_path":"archive/a.md","part":"journal","before":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"after":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"old_token":null},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","part":"scene","before":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"after":{"len":"45","sha256":"583e3a11dbea971e1ab85728ea3608f43ae16cbcdb90f4622c7f43d082b80307"},"old_token":"\"notes/b.excalidraw\""}],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"eca63d01233c525b50737e147b5cc4404e7a73bbe9faba61dd5ba148977ee6c3"},"private_pending":[{"path":"archive/.chan-write-new-1f-000000000000000a","role":"probe_leaf","witness":{"dev":"2049","id":"131200"}}],"paths":[{"path":"notes/a.md","new_path":"archive/a.md","phase":"retiring","draft":{"name":"a (recovered).md","id":"v1:7743ce348d9284d677a185f33295b92266cc435a5b5f775029b300066d26693a","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"}},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","phase":"pending","draft":null}],"sha256":"701fc5971ef560e1826246088359e955d942c9c85f1896a5ab60df55fad0de49"}"#;

/// The one file's record with its digest right and no source for its document.
const OPEN_UNSOURCED: &str = r#"{"format":1,"intent_id":"a0a1a2a3a4a5a6a7a8a9aaabacadaeaf","order":"13","src":"notes/a.md","dst":"archive/a.md","kind":"file","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"131080"},"dst":{"dev":"2049","id":"131090"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000007","probe_leaf":".chan-write-new-1f-0000000000000008","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[],"files":[],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"729ca3f6aa17c7941bf161c3ed4a9b6a327dacf048ebcdf2d1f472644bb8e651"}"#;

const OPEN_FILE_ID: &str = "000102030405060708090a0b0c0d0e0f";
const OPEN_EXT4_ID: &str = "101112131415161718191a1b1c1d1e1f";
const DONE_ID: &str = "505152535455565758595a5b5c5d5e5f";
const OPEN_FILE_DIGEST: &str = "44c85bc0673f014c5b897c3da6bd9d0202c67305ce16996fa5f98aa0911bb4c3";
const EPOCH_A: &str = "00112233445566778899aabbccddeeff";
const EPOCH_C: &str = "ffeeddccbbaa99887766554433221100";

/// A move store over an editor store in a directory of its own.
struct Fixture {
    store: MoveStore,
    records: Arc<SidecarStore>,
    _dir: tempfile::TempDir,
}

/// A store holding `files`, each put at its store-relative name with no
/// help from the store, as a previous process left it.
fn fixture(files: &[(&str, &[u8])]) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let records = SidecarStore::open(
        dir.path().join("editor-sessions"),
        dir.path(),
        RECOVERY_RECORD_LIMIT,
    )
    .unwrap();
    for (rel, bytes) in files {
        seed(&records, rel, bytes);
    }
    let records = Arc::new(records);
    Fixture {
        store: MoveStore::open(Arc::clone(&records)),
        records,
        _dir: dir,
    }
}

fn seed(records: &SidecarStore, rel: &str, bytes: &[u8]) {
    let path = records.root().join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// The stages one store's operations reached, in sequence, each with the
/// path it was named with.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<(String, Stage)>>>);

impl Seen {
    fn take(&self) -> Vec<(String, Stage)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// Watch the stages of `records`' operations until the guard drops: `act`
/// runs at each, and an error it answers fails that stage. Stages of every
/// other store are left alone.
fn watch(
    records: &SidecarStore,
    act: impl Fn(&str, Stage) -> io::Result<()> + Send + Sync + 'static,
) -> (Seen, stages::Observing) {
    let root = records.root().to_path_buf();
    let seen = Seen::default();
    let log = seen.clone();
    let observing = stages::observe(move |at, rel, stage| {
        if at != root {
            return Ok(());
        }
        log.0.lock().unwrap().push((rel.to_string(), stage));
        act(rel, stage)
    });
    (seen, observing)
}

/// Fail `stage` wherever it is reached, and no other.
fn fail_at(stage: Stage) -> impl Fn(&str, Stage) -> io::Result<()> + Send + Sync + 'static {
    move |_, reached| {
        if reached == stage {
            Err(io::Error::other("injected failure"))
        } else {
            Ok(())
        }
    }
}

fn at(rel: &str, stage: Stage) -> (String, Stage) {
    (rel.to_string(), stage)
}

/// The stages of a proof in `log`, in sequence.
fn proofs(log: Vec<(String, Stage)>) -> Vec<(String, Stage)> {
    let proof = |stage: &Stage| {
        matches!(
            stage,
            Stage::ProveRead
                | Stage::ProveFileSync
                | Stage::ProveDirSync
                | Stage::ProveClimbSync
                | Stage::ProveEnd
        )
    };
    log.into_iter().filter(|(_, stage)| proof(stage)).collect()
}

fn record(literal: &str) -> MoveIntent {
    match decode(literal.as_bytes()) {
        Decoded::Record(intent) => intent,
        Decoded::Malformed(why) => panic!("a golden record is malformed: {why}"),
    }
}

fn envelope(literal: &str) -> HeldMove {
    match decode_held(literal.as_bytes()) {
        Decoded::Record(held) => held,
        Decoded::Malformed(why) => panic!("a golden envelope is malformed: {why}"),
    }
}

/// Why `decoded` is no record, or `None` where it is one.
fn refusal<T>(decoded: Decoded<T>) -> Option<&'static str> {
    match decoded {
        Decoded::Record(_) => None,
        Decoded::Malformed(why) => Some(why),
    }
}

fn wire_of(literal: &str) -> IntentWire {
    serde_json::from_str(literal).unwrap()
}

/// The bytes of `wire` under its own digest, taken afresh: a record whose
/// bytes and digest are right whatever its values say.
fn resealed(mut wire: IntentWire) -> Vec<u8> {
    wire.sha256 = digest_of(&IntentValues(&wire)).unwrap();
    encode(&wire).unwrap()
}

/// Why the record `literal` is refused once `change` is made to its values
/// and its digest taken afresh, or `None` where it still decodes.
fn refused(literal: &str, change: impl FnOnce(&mut IntentWire)) -> Option<&'static str> {
    let mut wire = wire_of(literal);
    change(&mut wire);
    refusal(decode(&resealed(wire)))
}

/// The same for the envelope `literal`, its open record's own digest taken
/// afresh as well.
fn refused_held(literal: &str, change: impl FnOnce(&mut HeldWire)) -> Option<&'static str> {
    let mut wire: HeldWire = serde_json::from_str(literal).unwrap();
    change(&mut wire);
    wire.open.sha256 = digest_of(&IntentValues(&wire.open)).unwrap();
    wire.sha256 = digest_of(&HeldValues(&wire)).unwrap();
    refusal(decode_held(&encode(&wire).unwrap()))
}

fn unix(wire: &mut IntentWire) -> &mut UnixIdentity {
    match &mut wire.src_identity {
        IdentityWire::Unix(unix) => unix,
        IdentityWire::Windows(_) => panic!("the record is of the other shape"),
    }
}

fn windows(wire: &mut IntentWire) -> &mut WindowsIdentity {
    match &mut wire.src_identity {
        IdentityWire::Windows(windows) => windows,
        IdentityWire::Unix(_) => panic!("the record is of the other shape"),
    }
}

fn landed(wire: &mut IntentWire) -> &mut LandedWire {
    wire.moved_lineages[0].landed.as_mut().unwrap()
}

fn fsid(wire: &mut IntentWire) -> &mut [String; 2] {
    unix(wire).volume.fsid.as_mut().unwrap()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn ids(intents: &[MoveIntent]) -> Vec<(&str, bool)> {
    intents
        .iter()
        .map(|intent| (intent.intent_id(), intent.is_done()))
        .collect()
}

/// Every golden record is exactly the bytes the encoder writes for the
/// value it decodes to: the keys in their declared sequence, every key
/// present, a volume with no uuid spelling `"uuid":null`, and decodes to
/// the values it spells. A record whose lineage has no source is malformed
/// though its digest is right. A done record's lineages read back from a
/// store as the record holds them.
#[test]
fn move_intents_encode_in_declared_key_sequence_with_null_uuid() {
    let intents = [
        ("the file's open record", OPEN_FILE),
        ("ext4", OPEN_EXT4),
        ("btrfs", OPEN_BTRFS),
        ("apfs", OPEN_APFS),
        ("ntfs", OPEN_NTFS),
        ("the done record", DONE),
    ];
    for (which, literal) in intents {
        let wire = wire_of(literal);
        let encoded = String::from_utf8(encode(&wire).unwrap()).unwrap();
        assert_eq!(encoded, literal, "{which} encodes to its literal");
        let intent = record(literal);
        assert_eq!(intent.wire, wire, "{which} decodes to its values");
        assert_eq!(intent.bytes, literal.as_bytes(), "{which} keeps its bytes");
        assert_eq!(refused(literal, |_| {}), None, "{which} resealed as it is");
    }
    for (which, literal) in [("one debt", HELD_DEBT), ("two paths", HELD_PATHS)] {
        let wire: HeldWire = serde_json::from_str(literal).unwrap();
        let encoded = String::from_utf8(encode(&wire).unwrap()).unwrap();
        assert_eq!(
            encoded, literal,
            "the envelope with {which} encodes to its literal"
        );
        let held = envelope(literal);
        assert_eq!(held.bytes, literal.as_bytes(), "{which}");
        assert_eq!(held.open.wire, wire.open, "{which}: the record it holds");
        assert_eq!(held.open.bytes, encode(&wire.open).unwrap(), "{which}");
        let owed = |path: &String, role: PrivateRole, witness: &Option<Stamp>| {
            (path.clone(), role, witness.clone())
        };
        let debts: Vec<_> = held
            .debts
            .iter()
            .map(|debt| owed(&debt.path, debt.role, &debt.witness))
            .collect();
        let spelled: Vec<_> = wire
            .private_pending
            .iter()
            .map(|debt| owed(&debt.path, debt.role, &debt.witness))
            .collect();
        assert_eq!(debts, spelled, "{which}: each private name owed");
        let paths: Vec<_> = held
            .paths
            .iter()
            .map(|path| {
                let draft = path.draft.as_ref();
                let draft =
                    draft.map(|draft| (&draft.name, &draft.id, draft.len, hex(&draft.sha256)));
                (&path.path, &path.new_path, path.phase, draft)
            })
            .collect();
        let spelled: Vec<_> = wire
            .paths
            .iter()
            .map(|path| {
                let draft = path.draft.as_ref();
                let draft =
                    draft.map(|draft| (&draft.name, &draft.id, draft.len, draft.sha256.clone()));
                (&path.path, &path.new_path, path.phase, draft)
            })
            .collect();
        assert_eq!(paths, spelled, "{which}: each path held");
        assert_eq!(
            refused_held(literal, |_| {}),
            None,
            "{which} resealed as it is"
        );
    }

    for (which, literal) in [
        ("the file's", OPEN_FILE),
        ("ext4", OPEN_EXT4),
        ("btrfs", OPEN_BTRFS),
    ] {
        assert!(literal.contains(r#""uuid":null"#), "{which}: {literal}");
    }
    assert!(OPEN_BTRFS.contains(r#""subvol":"256""#), "{OPEN_BTRFS}");
    assert!(
        OPEN_APFS.contains(r#""fsid":null,"uuid":"3f2504e0-"#),
        "{OPEN_APFS}"
    );
    assert!(
        OPEN_NTFS.contains(r#""parents":{"src":{"dev":null,"#),
        "{OPEN_NTFS}"
    );

    let open = record(OPEN_FILE);
    assert_eq!(
        (open.intent_id(), open.order(), open.src(), open.dst()),
        (OPEN_FILE_ID, 13, "notes/a.md", "archive/a.md")
    );
    assert_eq!((open.is_done(), open.is_folder()), (false, false));
    let folder = record(OPEN_EXT4);
    assert_eq!((folder.is_done(), folder.is_folder()), (false, true));
    assert_eq!(folder.landed, vec![None]);
    let installed = record(OPEN_BTRFS);
    assert_eq!(
        installed.landed,
        vec![Some(Landed {
            len: 6,
            sha256: sha(b"hello\n"),
            version: Some(3),
            stamp: Stamp {
                dev: Some(38),
                id: "258".to_string(),
            },
            rooted: true,
            root: Some(RootFields {
                fs: "btrfs".to_string(),
                root_id: "256".to_string(),
                volume: RootVolume::Fsid([3_405_691_582, 4_277_009_102]),
                subvol: Some(256),
            }),
        })]
    );
    assert_eq!(
        open.wire
            .parents
            .src
            .number(&open.wire.src_identity)
            .map(|n| n.to_string()),
        Some("2049:131080".to_string())
    );
    let ntfs = record(OPEN_NTFS);
    assert_eq!(
        ntfs.wire
            .parents
            .dst
            .number(&ntfs.wire.src_identity)
            .map(|n| n.to_string()),
        Some("2882400001:00000000000000000005000000000005".to_string())
    );

    let debt = envelope(HELD_DEBT);
    assert_eq!(
        (debt.intent_id(), debt.open(), debt.beside()),
        (OPEN_FILE_ID, &open, None)
    );
    let leaf = "notes/.chan-write-new-1f-0000000000000007".to_string();
    assert_eq!(
        debt.debts(),
        [PrivateDebt::unproved(
            leaf.clone(),
            PrivateRole::PrivateLeaf
        )]
    );
    let owed = &debt.debts()[0];
    assert_eq!(
        (owed.path(), owed.role(), owed.is_witnessed()),
        (leaf.as_str(), PrivateRole::PrivateLeaf, false)
    );
    assert_eq!(debt.paths(), []);
    let held = envelope(HELD_PATHS);
    assert_eq!((held.intent_id(), held.open()), (OPEN_EXT4_ID, &folder));
    let probe = "archive/.chan-write-new-1f-000000000000000a";
    assert_eq!(
        held.debts(),
        [PrivateDebt {
            path: probe.to_string(),
            role: PrivateRole::ProbeLeaf,
            witness: Some(Stamp {
                dev: Some(2049),
                id: "131200".to_string(),
            }),
        }]
    );
    let owed = &held.debts()[0];
    assert_eq!(
        (owed.path(), owed.role(), owed.is_witnessed()),
        (probe, PrivateRole::ProbeLeaf, true)
    );
    assert_eq!(
        held.paths(),
        [
            HeldPath {
                path: "notes/a.md".to_string(),
                new_path: "archive/a.md".to_string(),
                phase: HeldPhase::Retiring,
                draft: Some(HeldDraft {
                    name: "a (recovered).md".to_string(),
                    id: format!("v1:{:x}", Sha256::digest(b"draft")),
                    len: 6,
                    sha256: sha(b"hello\n"),
                }),
            },
            HeldPath {
                path: "notes/b.excalidraw".to_string(),
                new_path: "archive/b.excalidraw".to_string(),
                phase: HeldPhase::Pending,
                draft: None,
            },
        ]
    );
    assert_eq!(record(OPEN_APFS).wire.beside.as_deref(), Some("notes copy"));

    assert_eq!(
        refusal(decode(OPEN_UNSOURCED.as_bytes())),
        Some("a moved lineage has no source")
    );

    let (config, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let library = Library::open_at(config.path().join("config.toml")).unwrap();
    library.register_workspace(root.path()).unwrap();
    let workspace = library.open_workspace(root.path()).unwrap();
    workspace.stop_open_recovery();
    let store = workspace.move_store().unwrap();
    assert!(std::ptr::eq(store, workspace.move_store().unwrap()));
    assert!(std::ptr::eq(
        &*store.records,
        workspace.editor_sessions().unwrap()
    ));
    let found = store.open_intents().unwrap();
    assert_eq!(
        (ids(&found.intents), found.held.len(), ids(&found.uncertain)),
        (vec![], 0, vec![]),
        "a store nothing moved in"
    );
    assert_eq!(found.unproved, Vec::<String>::new());
    let moves = workspace.paths().editor_sessions.join("moves");
    let held = workspace.paths().editor_sessions.join("moves-held");
    assert_eq!(
        (moves.exists(), held.exists()),
        (false, false),
        "a read makes no directory"
    );
    std::fs::create_dir(&moves).unwrap();
    std::fs::write(moves.join(format!("{DONE_ID}.json")), DONE).unwrap();
    let mappings = store.done_mappings().unwrap();
    assert_eq!(mappings.len(), 1, "{mappings:?}");
    let mapping = &mappings[0];
    assert_eq!(
        (
            mapping.intent_id(),
            mapping.src(),
            mapping.dst(),
            mapping.completed_at()
        ),
        (DONE_ID, "notes", "archive", 1_798_400_000_500)
    );
    for text in [&b"hello\n"[..], b"hello again\n"] {
        let digest = format!("{:x}", Sha256::digest(text));
        assert!(DONE.contains(&format!(
            r#""len":"{}","sha256":"{digest}","version""#,
            text.len()
        )));
    }
    let landed: Vec<_> = mapping
        .lineages()
        .map(|(path, new_path, epoch, landed)| {
            let image = (landed.size(), landed.sha256(), landed.version());
            (path, new_path, epoch, image)
        })
        .collect();
    assert_eq!(
        landed,
        [
            (
                "notes/a.md",
                "archive/a.md",
                EPOCH_A,
                (6, sha(b"hello\n"), Some(7))
            ),
            (
                "notes/c.md",
                "archive/c.md",
                EPOCH_C,
                (12, sha(b"hello again\n"), None)
            ),
        ]
    );
}

/// A record is refused for a key it does not have, a key given twice, keys
/// in another sequence, a value or a digest that is not the other's, and
/// white space; a file holding such bytes at a record's name is named as
/// unproved and is no move's record. A record whose bytes and digest are
/// right is refused as well where its values break one of a record's rules.
#[test]
fn move_intents_refuse_unknown_duplicate_misplaced_or_rehashed_keys() {
    let changed = |from: &str, to: &str| {
        assert_eq!(OPEN_FILE.matches(from).count(), 1, "{from}");
        OPEN_FILE.replace(from, to)
    };
    let end = format!(r#""sha256":"{OPEN_FILE_DIGEST}"}}"#);
    let unencoded = "its bytes are not the encoding of what they hold";
    let arms = [
        (
            "a key appended",
            changed(&end, &end.replace('}', r#","note":null}"#)),
            unencoded,
        ),
        (
            "a key repeated",
            changed(r#""order":"13","#, r#""order":"13","order":"13","#),
            "it is not the JSON of a record",
        ),
        (
            "two keys swapped",
            changed(
                r#""src":"notes/a.md","dst":"archive/a.md""#,
                r#""dst":"archive/a.md","src":"notes/a.md""#,
            ),
            unencoded,
        ),
        (
            "a value changed, the digest kept",
            changed(r#""order":"13""#, r#""order":"14""#),
            "its digest is not that of its values",
        ),
        (
            "the digest changed",
            changed(&end, &end.replace("44c8", "54c8")),
            "its digest is not that of its values",
        ),
        (
            "a space inserted",
            changed(r#"{"format":1,"#, r#"{"format": 1,"#),
            unencoded,
        ),
        (
            "a number spelled another way",
            changed(r#""order":"13""#, r#""order":"013""#),
            "it is not the JSON of a record",
        ),
    ];
    let name = format!("moves/{OPEN_FILE_ID}.json");
    for (which, bytes, why) in arms {
        assert_eq!(refusal(decode(bytes.as_bytes())), Some(why), "{which}");
        let fixture = fixture(&[(&name, bytes.as_bytes())]);
        let found = fixture.store.open_intents().unwrap();
        assert_eq!(found.unproved, [name.as_str()], "{which}");
        assert_eq!(
            (ids(&found.intents), found.held.len(), ids(&found.uncertain)),
            (vec![], 0, vec![]),
            "{which}"
        );
    }

    let fixture = fixture(&[(&name, OPEN_FILE.as_bytes())]);
    let found = fixture.store.open_intents().unwrap();
    assert_eq!(
        (ids(&found.intents), found.unproved),
        (vec![(OPEN_FILE_ID, false)], vec![]),
        "the record as it is"
    );

    let made = Some(".chan-write-new-1f-0000000000000007".to_string());
    let uuid = Some("3f2504e0-4f89-11d3-9a0c-0305e82c3301".to_string());
    let wire_fsid = Some(["1".to_string(), "2".to_string()]);
    let rules: Vec<(&str, Option<&'static str>, &'static str)> = vec![
        (
            "another format",
            refused(OPEN_FILE, |wire| wire.format = 2),
            "its format is not one this reader knows",
        ),
        (
            "an id in capitals",
            refused(OPEN_FILE, |wire| {
                wire.intent_id = wire.intent_id.to_uppercase()
            }),
            "its intent id is not 32 lowercase hex digits",
        ),
        (
            "an id cut short",
            refused(OPEN_FILE, |wire| wire.intent_id.truncate(31)),
            "its intent id is not 32 lowercase hex digits",
        ),
        (
            "a file system of no shape",
            refused(OPEN_FILE, |wire| unix(wire).fs = "xfs".to_string()),
            "its file system is not one of its identity's shape",
        ),
        (
            "a file system of the other shape",
            refused(OPEN_NTFS, |wire| windows(wire).fs = "ext4".to_string()),
            "its file system is not one of its identity's shape",
        ),
        (
            "an entry on another device than its root",
            refused(OPEN_FILE, |wire| unix(wire).dev += 1),
            "its entry is not on the device of its root",
        ),
        (
            "an fsid word with a leading zero",
            refused(OPEN_FILE, |wire| fsid(wire)[0].insert(0, '0')),
            "an fsid word is not a canonical 32-bit decimal",
        ),
        (
            "an fsid word with a sign",
            refused(OPEN_FILE, |wire| fsid(wire)[0] = "-1".to_string()),
            "an fsid word is not a canonical 32-bit decimal",
        ),
        (
            "an fsid word past 32 bits",
            refused(OPEN_FILE, |wire| fsid(wire)[1] = "4294967296".to_string()),
            "an fsid word is not a canonical 32-bit decimal",
        ),
        (
            "a uuid on ext4",
            refused(OPEN_FILE, |wire| unix(wire).volume.uuid = uuid.clone()),
            "an ext4 or btrfs volume is named by a uuid",
        ),
        (
            "a uuid on btrfs",
            refused(OPEN_BTRFS, |wire| unix(wire).volume.uuid = uuid.clone()),
            "an ext4 or btrfs volume is named by a uuid",
        ),
        (
            "an fsid on apfs",
            refused(OPEN_APFS, |wire| unix(wire).volume.fsid = wire_fsid.clone()),
            "an apfs volume is named by an fsid",
        ),
        (
            "a short file id",
            refused(OPEN_NTFS, |wire| windows(wire).root_id.truncate(31)),
            "a file id of its identity is not 32 lowercase hex digits",
        ),
        (
            "a parent with no device in a record with devices",
            refused(OPEN_FILE, |wire| wire.parents.src.dev = None),
            "a stamp is not of its identity's shape",
        ),
        (
            "a parent whose inode is no number",
            refused(OPEN_FILE, |wire| wire.parents.dst.id = "0x10".to_string()),
            "a stamp is not of its identity's shape",
        ),
        (
            "a parent whose inode has a leading zero",
            refused(OPEN_FILE, |wire| wire.parents.dst.id.insert(0, '0')),
            "a stamp is not of its identity's shape",
        ),
        (
            "a parent whose inode has a sign",
            refused(OPEN_FILE, |wire| wire.parents.dst.id.insert(0, '+')),
            "a stamp is not of its identity's shape",
        ),
        (
            "a parent with a device in a record with none",
            refused(OPEN_NTFS, |wire| wire.parents.src.dev = Some(1)),
            "a stamp is not of its identity's shape",
        ),
        (
            "a witness of the other shape",
            refused(OPEN_BTRFS, |wire| {
                wire.placeholder = Some(wire_of(OPEN_NTFS).parents.src)
            }),
            "a stamp is not of its identity's shape",
        ),
        (
            "a source with no device",
            refused(OPEN_FILE, |wire| wire.sources[0].dev = None),
            "a source's stamp is not of its identity's shape",
        ),
        (
            "a source's digest in capitals",
            refused(OPEN_FILE, |wire| {
                wire.sources[0].sha256 = wire.sources[0].sha256.to_uppercase();
            }),
            "a digest is not 64 lowercase hex digits",
        ),
        (
            "sources out of sequence",
            refused(OPEN_EXT4, |wire| wire.sources.swap(0, 1)),
            "its sources are not sorted by path, each path once",
        ),
        (
            "a source twice",
            refused(OPEN_EXT4, |wire| wire.sources[1] = wire.sources[0].clone()),
            "its sources are not sorted by path, each path once",
        ),
        (
            "a drawing with no source",
            refused(OPEN_EXT4, |wire| wire.sources.truncate(1)),
            "a moved drawing has no source",
        ),
        (
            "a lineage's epoch in capitals",
            refused(OPEN_FILE, |wire| {
                let epoch = &mut wire.moved_lineages[0].epoch;
                *epoch = epoch.to_uppercase();
            }),
            "a lineage's epoch is not 32 lowercase hex digits",
        ),
        (
            "a lineage's epoch cut short",
            refused(OPEN_FILE, |wire| wire.moved_lineages[0].epoch.truncate(31)),
            "a lineage's epoch is not 32 lowercase hex digits",
        ),
        (
            "a lineage twice",
            refused(DONE, |wire| {
                wire.moved_lineages[1] = wire.moved_lineages[0].clone()
            }),
            "its lineages are not sorted by path, each path once",
        ),
        (
            "a part twice",
            refused(OPEN_EXT4, |wire| wire.files[1] = wire.files[0].clone()),
            "its files are not sorted by path and part, each part once",
        ),
        (
            "an alias twice",
            refused(OPEN_APFS, |wire| wire.aliases[1] = wire.aliases[0].clone()),
            "its aliases are not sorted by depth and name, each name once",
        ),
        (
            "lineages out of sequence",
            refused(DONE, |wire| wire.moved_lineages.swap(0, 1)),
            "its lineages are not sorted by path, each path once",
        ),
        (
            "the parts of a path out of sequence",
            refused(OPEN_EXT4, |wire| wire.files.swap(0, 1)),
            "its files are not sorted by path and part, each part once",
        ),
        (
            "a part's digest cut short",
            refused(OPEN_EXT4, |wire| wire.files[0].after.sha256.truncate(63)),
            "a digest is not 64 lowercase hex digits",
        ),
        (
            "a deeper alias first",
            refused(OPEN_APFS, |wire| wire.aliases.swap(0, 1)),
            "its aliases are not sorted by depth and name, each name once",
        ),
        (
            "aliases of one depth out of sequence",
            refused(OPEN_APFS, |wire| wire.aliases.swap(1, 2)),
            "its aliases are not sorted by depth and name, each name once",
        ),
        (
            "a private name in no writer's shape",
            refused(OPEN_FILE, |wire| {
                wire.probe_leaf = Some("visible.md".to_string())
            }),
            "a private name is not one the atomic writer makes",
        ),
        (
            "a spare name in no writer's shape",
            refused(OPEN_APFS, |wire| {
                wire.case_spare.as_mut().unwrap().leaf = "spare".to_string();
            }),
            "a private name is not one the atomic writer makes",
        ),
        (
            "a name beside that is a path",
            refused(OPEN_APFS, |wire| {
                wire.beside = Some("notes/copy".to_string())
            }),
            "a name beside or between is not one path component",
        ),
        (
            "a store name between that climbs",
            refused(OPEN_APFS, |wire| wire.lineage_tmp = Some("..".to_string())),
            "a name beside or between is not one path component",
        ),
        (
            "an alias through no name",
            refused(OPEN_APFS, |wire| wire.aliases[2].tmp = String::new()),
            "a name beside or between is not one path component",
        ),
        (
            "a landed image whose inode is no number",
            refused(OPEN_BTRFS, |wire| landed(wire).id = "one".to_string()),
            "a landed image is not what its source entry holds",
        ),
        (
            "a landed image with another file's inode",
            refused(OPEN_BTRFS, |wire| landed(wire).id = "259".to_string()),
            "a landed image is not what its source entry holds",
        ),
        (
            "a landed image of another length",
            refused(OPEN_BTRFS, |wire| landed(wire).len += 1),
            "a landed image is not what its source entry holds",
        ),
        (
            "a landed image with another file's digest",
            refused(OPEN_BTRFS, |wire| {
                landed(wire).sha256 = wire.sources[1].sha256.clone();
            }),
            "a landed image is not what its source entry holds",
        ),
        (
            "an open record not installed with a landed image",
            refused(OPEN_BTRFS, |wire| wire.installed = false),
            "an open record's lineages have not landed as it is installed",
        ),
        (
            "an open record installed with no landed image",
            refused(OPEN_FILE, |wire| wire.installed = true),
            "an open record's lineages have not landed as it is installed",
        ),
        (
            "an open record with a completion time",
            refused(OPEN_FILE, |wire| wire.completed_at = Some(1)),
            "an open record has a completion time",
        ),
        (
            "a done record that is not installed",
            refused(DONE, |wire| wire.installed = false),
            "a done record is not installed and completed",
        ),
        (
            "a done record with no completion time",
            refused(DONE, |wire| wire.completed_at = None),
            "a done record is not installed and completed",
        ),
        (
            "a done record with a lineage that has not landed",
            refused(DONE, |wire| wire.moved_lineages[1].landed = None),
            "a done record has a lineage that has not landed",
        ),
        (
            "a done record with a private name",
            refused(DONE, |wire| wire.private_leaf = made.clone()),
            "a done record names a private entry",
        ),
        (
            "a done record with a probe name",
            refused(DONE, |wire| wire.probe_leaf = made.clone()),
            "a done record names a private entry",
        ),
        (
            "a done record with a witness",
            refused(DONE, |wire| {
                wire.placeholder = Some(wire.parents.src.clone())
            }),
            "a done record names a private entry",
        ),
        (
            "a done record with a spare name",
            refused(DONE, |wire| wire.case_spare = wire_of(OPEN_APFS).case_spare),
            "a done record names a private entry",
        ),
        (
            "a done record with a name beside",
            refused(DONE, |wire| wire.beside = Some("notes copy".to_string())),
            "a done record names a private entry",
        ),
        (
            "an envelope over a done record",
            refused_held(HELD_DEBT, |wire| wire.open = wire_of(DONE)),
            "the record it holds is not open",
        ),
        (
            "an envelope over a record that breaks a rule",
            refused_held(HELD_DEBT, |wire| wire.open.completed_at = Some(1)),
            "an open record has a completion time",
        ),
        (
            "an envelope of another format",
            refused_held(HELD_DEBT, |wire| wire.format = 2),
            "its format is not one this reader knows",
        ),
        (
            "a private name's path through a dot",
            refused_held(HELD_DEBT, |wire| {
                wire.private_pending[0].path = format!("notes/./{}", made.as_deref().unwrap());
            }),
            "a private name's path is not a relative path as it is stored",
        ),
        (
            "a private name's path from the top",
            refused_held(HELD_DEBT, |wire| {
                wire.private_pending[0].path.insert(0, '/')
            }),
            "a private name's path is not a relative path as it is stored",
        ),
        (
            "a private name's path that climbs",
            refused_held(HELD_DEBT, |wire| {
                wire.private_pending[0].path = format!("notes/../{}", made.as_deref().unwrap());
            }),
            "a private name's path is not a relative path as it is stored",
        ),
        (
            "a private name owed in no writer's shape",
            refused_held(HELD_DEBT, |wire| {
                wire.private_pending[0].path = "notes/visible.md".to_string();
            }),
            "a private name is not one the atomic writer makes",
        ),
        (
            "a probe name owed in no writer's shape",
            refused_held(HELD_PATHS, |wire| {
                wire.private_pending[0].path = "archive/visible.md".to_string();
            }),
            "a private name is not one the atomic writer makes",
        ),
        (
            "a spare name owed in no writer's shape",
            refused_held(HELD_DEBT, |wire| {
                wire.private_pending[0].role = PrivateRole::CaseSpare;
                wire.private_pending[0].path = "notes/visible.md".to_string();
            }),
            "a private name is not one the atomic writer makes",
        ),
        (
            "a debt whose witness is of the other shape",
            refused_held(HELD_PATHS, |wire| {
                wire.private_pending[0].witness.as_mut().unwrap().dev = None
            }),
            "a witness is not of its identity's shape",
        ),
        (
            "a draft's digest in capitals",
            refused_held(HELD_PATHS, |wire| {
                let draft = wire.paths[0].draft.as_mut().unwrap();
                draft.sha256 = draft.sha256.to_uppercase();
            }),
            "a digest is not 64 lowercase hex digits",
        ),
        (
            "more bytes than a record may have",
            refusal(decode(&vec![b' '; RECOVERY_RECORD_LIMIT as usize + 1])),
            "it is longer than a record may be",
        ),
    ];
    for (which, refused, why) in rules {
        assert_eq!(refused, Some(why), "{which}");
    }

    let beside = refused_held(HELD_DEBT, |wire| {
        wire.private_pending[0].role = PrivateRole::Beside;
        wire.private_pending[0].path = "notes/a copy.md".to_string();
    });
    assert_eq!(beside, None, "a name owed beside is in no writer's shape");
}

/// A held envelope and a done record are answered as such only once the
/// call's own barrier proved each: its file read again and synced, its
/// directory and the directories above it synced, its name looked at again.
/// A barrier that fails answers them as uncertain and maps nothing, and a
/// record that fails alone leaves the others of its directory their own
/// answers. A directory's records are proved at most 32 at a time, each such
/// run with a directory sync of its own.
#[test]
fn a_record_is_answered_only_after_its_fresh_barrier() {
    let done = format!("moves/{DONE_ID}.json");
    let held = format!("moves-held/{OPEN_FILE_ID}.json");
    let fixture = fixture(&[(&done, DONE.as_bytes()), (&held, HELD_DEBT.as_bytes())]);

    for shared in [Stage::ProveDirSync, Stage::ProveClimbSync] {
        let (_seen, _failing) = watch(&fixture.records, fail_at(shared));
        let found = fixture.store.open_intents().unwrap();
        assert_eq!(found.held, [], "{shared:?}: an envelope not proved");
        assert_eq!(
            ids(&found.uncertain),
            [(DONE_ID, true), (OPEN_FILE_ID, false)],
            "{shared:?}"
        );
        assert_eq!((ids(&found.intents), found.unproved), (vec![], vec![]));
        let mappings = fixture.store.done_mappings().unwrap();
        assert_eq!(mappings, [], "{shared:?}: a done record not proved");
        let answers = fixture.store.prove_scan(&fixture.store.scan());
        assert!(
            matches!(
                answers.as_slice(),
                [Outcome::Unknown(_), Outcome::Unknown(_)]
            ),
            "{shared:?}: {answers:?}"
        );
    }

    {
        let (seen, _watching) = watch(&fixture.records, |_, _| Ok(()));
        let found = fixture.store.open_intents().unwrap();
        assert_eq!(found.held, [envelope(HELD_DEBT)]);
        assert_eq!((ids(&found.uncertain), found.unproved), (vec![], vec![]));
        let proved = proofs(seen.take());
        let expected = [
            at(&done, Stage::ProveRead),
            at(&done, Stage::ProveFileSync),
            at("moves", Stage::ProveDirSync),
            at("moves", Stage::ProveClimbSync),
            at(&done, Stage::ProveEnd),
            at(&held, Stage::ProveRead),
            at(&held, Stage::ProveFileSync),
            at("moves-held", Stage::ProveDirSync),
            at("moves-held", Stage::ProveClimbSync),
            at(&held, Stage::ProveEnd),
        ];
        assert_eq!(proved, expected);
        let mappings = fixture.store.done_mappings().unwrap();
        let mapped: Vec<&str> = mappings.iter().map(DoneMapping::intent_id).collect();
        assert_eq!(mapped, [DONE_ID]);
    }

    let open = format!("{OPEN_FILE_ID}.json");
    seed(
        &fixture.records,
        &format!("moves/{open}"),
        OPEN_FILE.as_bytes(),
    );
    let name = format!("{DONE_ID}.json");
    let both = [
        (open.as_str(), OPEN_FILE.as_bytes()),
        (name.as_str(), DONE.as_bytes()),
    ];
    let alone = [
        (Stage::ProveRead, false),
        (Stage::ProveFileSync, true),
        (Stage::ProveEnd, true),
    ];
    for (stage, unknown) in alone {
        let (failing, rel) = (done.clone(), format!("moves/{open}"));
        let (seen, _failing) = watch(&fixture.records, move |at, reached| {
            if at == failing && reached == stage {
                Err(io::Error::other("injected failure"))
            } else {
                Ok(())
            }
        });
        let answers = fixture.records.reprove_in("moves", &both);
        let answered = (
            matches!(answers[1], Outcome::Unknown(_)),
            matches!(answers[1], Outcome::NotDone(_)),
        );
        assert!(
            matches!(answers[0], Outcome::Done(())),
            "{stage:?}: {answers:?}"
        );
        assert_eq!(answered, (unknown, !unknown), "{stage:?}: {answers:?}");
        let log = proofs(seen.take());
        let ended = |rel: &str| log.contains(&at(rel, Stage::ProveEnd));
        let reached = stage == Stage::ProveEnd;
        assert_eq!(
            (ended(&rel), ended(&done)),
            (true, reached),
            "{stage:?}: {log:?}"
        );
    }

    {
        let failing = done.clone();
        let (_seen, _failing) = watch(&fixture.records, move |at, reached| {
            if at == failing && reached == Stage::ProveRead {
                Err(io::Error::other("injected failure"))
            } else {
                Ok(())
            }
        });
        let found = fixture.store.open_intents().unwrap();
        assert_eq!(ids(&found.intents), [(OPEN_FILE_ID, false)]);
        assert_eq!(ids(&found.uncertain), [(DONE_ID, true)]);
        assert_eq!(found.held, [envelope(HELD_DEBT)]);
        assert_eq!(found.unproved, Vec::<String>::new());
        let mappings = fixture.store.done_mappings().unwrap();
        assert_eq!(mappings, [], "the done record alone is not proved");
    }

    let other = [(name.as_str(), OPEN_FILE.as_bytes())];
    let answers = fixture.records.reprove_in("moves", &other);
    assert!(
        matches!(
            answers.as_slice(),
            [Outcome::NotDone(ChanError::WriteConflict {
                current_mtime_ns: None
            })]
        ),
        "other bytes at the name: {answers:?}"
    );
    let longer = [DONE.as_bytes(), b" "].concat();
    for bytes in [&longer[..], &DONE.as_bytes()[..DONE.len() - 1]] {
        let answers = fixture
            .records
            .reprove_in("moves", &[(name.as_str(), bytes)]);
        assert!(
            matches!(answers.as_slice(), [Outcome::NotDone(_)]),
            "{answers:?}"
        );
    }
    let absent = [("ffffffffffffffffffffffffffffffff.json", DONE.as_bytes())];
    for dir in ["moves", "no-such-directory"] {
        let answers = fixture.records.reprove_in(dir, &absent);
        assert!(
            matches!(answers.as_slice(), [Outcome::NotDone(_)]),
            "{dir}: {answers:?}"
        );
    }

    #[cfg(unix)]
    {
        let path = fixture.records.root().join(&done);
        let (replaced, aside) = (done.clone(), path.with_extension("aside"));
        let (_seen, _replacing) = watch(&fixture.records, move |at, reached| {
            if at == replaced && reached == Stage::ProveEnd {
                std::fs::write(&aside, DONE)?;
                std::fs::rename(&aside, &path)?;
            }
            Ok(())
        });
        let answers = fixture
            .records
            .reprove_in("moves", &[(name.as_str(), DONE.as_bytes())]);
        assert!(
            matches!(answers.as_slice(), [Outcome::Unknown(_)]),
            "another file with the same bytes at the name: {answers:?}"
        );
    }

    let fixture = self::fixture(&[]);
    let ids: Vec<String> = (0..33).map(|n| format!("{n:032x}")).collect();
    for id in &ids {
        let mut wire = wire_of(DONE);
        wire.intent_id.clone_from(id);
        seed(
            &fixture.records,
            &format!("moves/{id}.json"),
            &resealed(wire),
        );
    }
    let (seen, _watching) = watch(&fixture.records, |_, _| Ok(()));
    let mappings = fixture.store.done_mappings().unwrap();
    let log = proofs(seen.take());
    let syncs: Vec<usize> = (0..log.len())
        .filter(|at| log[*at] == self::at("moves", Stage::ProveDirSync))
        .collect();
    assert_eq!(syncs.len(), 2, "{log:?}");
    let reads = |log: &[(String, Stage)]| {
        let read = |(_, stage): &&(String, Stage)| *stage == Stage::ProveRead;
        log.iter().filter(read).count()
    };
    assert!(reads(&log[..syncs[0]]) <= 32, "{log:?}");
    assert_eq!(reads(&log), 33, "{log:?}");
    let mapped: Vec<&str> = mappings.iter().map(DoneMapping::intent_id).collect();
    assert_eq!(mapped, ids);
}

/// A file is a record only under the name of the intent it holds: a valid
/// record under another intent's name, a name of another shape, anything
/// but a regular file, a file past the bound of a record and one that
/// cannot be read are each named as unproved, as is a directory that cannot
/// be listed. A name that holds nothing by the time it is read is no record
/// and is not named. A name the atomic writer gives its temporaries is left
/// alone whatever it holds: never opened, and in no list.
#[test]
fn only_a_file_named_for_its_intent_is_a_record() {
    let own = format!("moves/{OPEN_FILE_ID}.json");
    let folder = format!("moves/{OPEN_EXT4_ID}.json");
    let copy = "moves/ffffffffffffffffffffffffffffffff.json";
    let held_copy = "moves-held/ffffffffffffffffffffffffffffffff.json";
    let temporary = "moves/.chan-write-new-1f-0000000000000007";
    let held_temporary = "moves-held/.chan-write-2a-0000000000000001";
    let unnamed = "moves/notes.json";
    let bare = format!("moves/{DONE_ID}");
    let unread = "moves/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json";
    let gone = "moves/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.json";
    let oversize = "moves/cccccccccccccccccccccccccccccccc.json";
    let fifo = "moves/dddddddddddddddddddddddddddddddd.json";
    let directory = "moves/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee.json";
    let fixture = fixture(&[
        (&folder, OPEN_EXT4.as_bytes()),
        (&own, OPEN_FILE.as_bytes()),
        (copy, OPEN_FILE.as_bytes()),
        (held_copy, HELD_DEBT.as_bytes()),
        (temporary, OPEN_FILE.as_bytes()),
        (held_temporary, HELD_DEBT.as_bytes()),
        (unnamed, OPEN_FILE.as_bytes()),
        (&bare, DONE.as_bytes()),
        (unread, OPEN_FILE.as_bytes()),
        (gone, OPEN_FILE.as_bytes()),
        (oversize, b""),
    ]);
    let root = fixture.records.root().to_path_buf();
    std::fs::create_dir(root.join(directory)).unwrap();
    let sparse = std::fs::File::options()
        .write(true)
        .open(root.join(oversize));
    sparse.unwrap().set_len(RECOVERY_RECORD_LIMIT + 1).unwrap();
    // A special file can be made only where the platform has one to make.
    #[cfg(unix)]
    {
        let made = std::process::Command::new("mkfifo")
            .arg(root.join(fifo))
            .status()
            .unwrap();
        assert!(made.success(), "mkfifo: {made}");
    }
    let unproved: Vec<String> = [
        Some(bare.as_str()),
        Some(unread),
        Some(oversize),
        cfg!(unix).then_some(fifo),
        Some(directory),
        Some(copy),
        Some(unnamed),
        Some(held_copy),
    ]
    .into_iter()
    .flatten()
    .map(str::to_string)
    .collect();

    let (seen, _watching) = watch(&fixture.records, move |rel, stage| {
        if rel == gone && stage == Stage::ReadLook {
            std::fs::remove_file(root.join(gone))?;
        }
        if rel == unread && stage == Stage::ReadOpen {
            return Err(io::Error::other("injected failure"));
        }
        Ok(())
    });
    let found = fixture.store.open_intents().unwrap();
    let log = seen.take();
    assert_eq!(found.unproved, unproved);
    assert_eq!(
        ids(&found.intents),
        [(OPEN_FILE_ID, false), (OPEN_EXT4_ID, false)]
    );
    assert_eq!((found.held.len(), ids(&found.uncertain)), (0, vec![]));
    assert!(fixture.store.done_mappings().unwrap().is_empty());
    assert_eq!(
        unresolved_in(&fixture.records),
        (vec![own.clone(), folder.clone()], unproved),
        "what holds a wipe of the store back"
    );

    assert!(log.contains(&at(copy, Stage::ReadOpen)), "{log:?}");
    assert!(log.contains(&at(gone, Stage::ReadLook)), "{log:?}");
    let named = |name: &str| log.iter().filter(|(rel, _)| rel == name).count();
    assert_eq!(
        (
            named(temporary),
            named(held_temporary),
            named(unnamed),
            named(&bare)
        ),
        (0, 0, 0, 0),
        "{log:?}"
    );

    let fixture = self::fixture(&[
        (&own, OPEN_FILE.as_bytes()),
        ("moves-held", b"a file where a directory is listed"),
    ]);
    let found = fixture.store.open_intents().unwrap();
    assert_eq!(
        (ids(&found.intents), found.unproved),
        (vec![(OPEN_FILE_ID, false)], vec!["moves-held/".to_string()]),
        "a directory that cannot be listed"
    );
}

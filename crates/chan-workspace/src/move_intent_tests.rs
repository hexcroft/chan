use super::*;
use crate::error::ChanError;
use crate::library::Library;
use crate::move_hooks::{self, Point, Transition};
use crate::move_kill_tests::{self, Fail, KillAt, Scope};
use crate::sidecar_store::stages::{self, Stage};
use std::io;
use std::sync::Mutex;

// The records below are literal bytes made by a generator that shares no
// code with the encoder: each is what a correct encoder must write.

/// An open record of one file's move on ext4, its one source a dirty document.
pub(crate) const OPEN_FILE: &str = r#"{"format":1,"intent_id":"000102030405060708090a0b0c0d0e0f","order":"13","src":"notes/a.md","dst":"archive/a.md","kind":"file","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"131080"},"dst":{"dev":"2049","id":"131090"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000007","probe_leaf":".chan-write-new-1f-0000000000000008","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"}],"files":[],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"44c85bc0673f014c5b897c3da6bd9d0202c67305ce16996fa5f98aa0911bb4c3"}"#;

/// A held envelope over that record: one private name owed, no path.
const HELD_DEBT: &str = r#"{"format":1,"open":{"format":1,"intent_id":"000102030405060708090a0b0c0d0e0f","order":"13","src":"notes/a.md","dst":"archive/a.md","kind":"file","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"131080"},"dst":{"dev":"2049","id":"131090"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000007","probe_leaf":".chan-write-new-1f-0000000000000008","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"}],"files":[],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"44c85bc0673f014c5b897c3da6bd9d0202c67305ce16996fa5f98aa0911bb4c3"},"private_pending":[{"path":"notes/.chan-write-new-1f-0000000000000007","role":"private_leaf","witness":null}],"paths":[],"sha256":"2b05992e80d41bba40016be539281c86561ad58de049b6656868191734d1d727"}"#;

/// An open record of a folder's move on ext4: a document and a drawing, every kind of store part.
pub(crate) const OPEN_EXT4: &str = r#"{"format":1,"intent_id":"101112131415161718191a1b1c1d1e1f","order":"14","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131072","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"2"},"dst":{"dev":"2049","id":"2"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000009","probe_leaf":".chan-write-new-1f-000000000000000a","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":"2049","id":"131074","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"}],"files":[{"path":"notes/a.md","new_path":"archive/a.md","part":"lineage","before":{"len":"61","sha256":"bb1420d3a3ebb7082782253989d957b73188ce5ad250c9e1234bdb780d11e12a"},"after":{"len":"63","sha256":"082f0aafe452fd4c8666805f7fb2c0045e2d4f47d2a1e5a376bd1e246f897e74"},"old_token":null},{"path":"notes/a.md","new_path":"archive/a.md","part":"tail","before":{"len":"5","sha256":"72ff6b02949dad95006c343e3db3150090d3afb49f6bbdb92fdc17607997a85c"},"after":{"len":"5","sha256":"72ff6b02949dad95006c343e3db3150090d3afb49f6bbdb92fdc17607997a85c"},"old_token":null},{"path":"notes/a.md","new_path":"archive/a.md","part":"document","before":{"len":"38","sha256":"3a7848ccf9b880e1c0cde3ef9d476d298487b7bb4aefb139efa3e6b2b0e4c019"},"after":{"len":"40","sha256":"98ab54c65ff74a971fdec3ef6593864e8cd59c1f6e2ff6bb27e02ea74b31b7d7"},"old_token":"\"notes/a.md\""},{"path":"notes/a.md","new_path":"archive/a.md","part":"journal","before":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"after":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"old_token":null},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","part":"scene","before":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"after":{"len":"45","sha256":"583e3a11dbea971e1ab85728ea3608f43ae16cbcdb90f4622c7f43d082b80307"},"old_token":"\"notes/b.excalidraw\""}],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"eca63d01233c525b50737e147b5cc4404e7a73bbe9faba61dd5ba148977ee6c3"}"#;

/// The same on btrfs, a subvolume recorded, its private name witnessed and its parts installed.
const OPEN_BTRFS: &str = r#"{"format":1,"intent_id":"202122232425262728292a2b2c2d2e2f","order":"15","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"btrfs","root_dev":"38","root_ino":"256","dev":"38","ino":"257","volume":{"fsid":["3405691582","4277009102"],"uuid":null},"subvol":"256"},"parents":{"src":{"dev":"38","id":"256"},"dst":{"dev":"38","id":"256"}},"case_only":false,"private_leaf":".chan-write-new-2b-0000000000000001","probe_leaf":".chan-write-new-2b-0000000000000002","placeholder":{"dev":"38","id":"300"},"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":{"id":"258","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03","version":"3"}}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"clean","dev":"38","id":"258","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":"38","id":"259","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"}],"files":[{"path":"notes/a.md","new_path":"archive/a.md","part":"document","before":{"len":"38","sha256":"3a7848ccf9b880e1c0cde3ef9d476d298487b7bb4aefb139efa3e6b2b0e4c019"},"after":{"len":"40","sha256":"98ab54c65ff74a971fdec3ef6593864e8cd59c1f6e2ff6bb27e02ea74b31b7d7"},"old_token":"\"notes/a.md\""},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","part":"scene","before":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"after":{"len":"45","sha256":"583e3a11dbea971e1ab85728ea3608f43ae16cbcdb90f4622c7f43d082b80307"},"old_token":"\"notes/b.excalidraw\""}],"installed":true,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"371d41cdbc5d043e69fa1cbd62f1bbe2e34ea98d4d23e152cdd6539e7b26c31c"}"#;

/// A change of a folder's case on apfs: a volume named by its uuid, a spare name, a name beside, and the store's own renames.
const OPEN_APFS: &str = r#"{"format":1,"intent_id":"303132333435363738393a3b3c3d3e3f","order":"16","src":"notes","dst":"Notes","kind":"dir","src_identity":{"fs":"apfs","root_dev":"16777234","root_ino":"2","dev":"16777234","ino":"8650131","volume":{"fsid":null,"uuid":"3f2504e0-4f89-11d3-9a0c-0305e82c3301"},"subvol":null},"parents":{"src":{"dev":"16777234","id":"2"},"dst":{"dev":"16777234","id":"2"}},"case_only":true,"private_leaf":null,"probe_leaf":null,"placeholder":null,"case_spare":{"leaf":".chan-write-new-2a-0000000000000003","witness":{"dev":"16777234","id":"8650200"}},"beside":"notes copy","lineage_tmp":"moves-tmp/303132333435363738393a3b3c3d3e3f-root","aliases":[{"from":"v1/scenes/notes","to":"v1/scenes/Notes","tmp":"moves-tmp/303132333435363738393a3b3c3d3e3f-a0"},{"from":"lineage/d/Notes/F","to":"lineage/d/Notes/f","tmp":"moves-tmp/303132333435363738393a3b3c3d3e3f-a1"},{"from":"v1/scenes/Notes/B.excalidraw.json","to":"v1/scenes/Notes/b.excalidraw.json","tmp":"moves-tmp/303132333435363738393a3b3c3d3e3f-a2"}],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"Notes/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"Notes/a.md","kind":"document","state":"dirty","dev":"16777234","id":"8650132","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"Notes/b.excalidraw","kind":"drawing","state":"clean","dev":"16777234","id":"8650133","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"}],"files":[{"path":"notes/a.md","new_path":"Notes/a.md","part":"lineage","before":{"len":"61","sha256":"bb1420d3a3ebb7082782253989d957b73188ce5ad250c9e1234bdb780d11e12a"},"after":{"len":"61","sha256":"bb1420d3a3ebb7082782253989d957b73188ce5ad250c9e1234bdb780d11e12a"},"old_token":null},{"path":"notes/b.excalidraw","new_path":"Notes/b.excalidraw","part":"scene","before":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"after":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"old_token":"\"notes/b.excalidraw\""}],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"d0781f650a30b2abe3ae21cc4f362745d92edefc993f07ca286a0c1dc3c51cdf"}"#;

/// The same folder on ntfs: the other shape of identity, every device null and every file id 128 bits.
const OPEN_NTFS: &str = r#"{"format":1,"intent_id":"404142434445464748494a4b4c4d4e4f","order":"17","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"ntfs","volume_guid":"8e1d7f2a-3b4c-4d5e-9f60-718293a4b5c6","serial":"2882400001","root_id":"00000000000000000005000000000005","id":"000000000000000000070000000a11ce"},"parents":{"src":{"dev":null,"id":"00000000000000000005000000000005"},"dst":{"dev":null,"id":"00000000000000000005000000000005"}},"case_only":false,"private_leaf":null,"probe_leaf":null,"placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":null,"id":"000000000000000000080000000b0b01","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":null,"id":"000000000000000000090000000d0d02","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"}],"files":[{"path":"notes/a.md","new_path":"archive/a.md","part":"journal","before":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"after":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"old_token":null},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","part":"scene","before":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"after":{"len":"45","sha256":"583e3a11dbea971e1ab85728ea3608f43ae16cbcdb90f4622c7f43d082b80307"},"old_token":"\"notes/b.excalidraw\""}],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"fb8e2c8a940710a8632df3bb49a8a85e1b025bcbc89fc697bdbbfed54381959f"}"#;

/// A done record: two documents landed, one at a version and one at none, and a drawing.
const DONE: &str = r#"{"format":1,"intent_id":"505152535455565758595a5b5c5d5e5f","order":"12","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131072","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"2"},"dst":{"dev":"2049","id":"2"}},"case_only":false,"private_leaf":null,"probe_leaf":null,"placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":{"id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03","version":"7"}},{"path":"notes/c.md","epoch":"ffeeddccbbaa99887766554433221100","new_path":"archive/c.md","landed":{"id":"131075","len":"12","sha256":"d9a4c6676a62cb3b8ca0b8459ab341837cdba8543316c8574b454ccc24d4c690","version":null}}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"clean","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":"2049","id":"131074","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"},{"path":"notes/c.md","new_path":"archive/c.md","kind":"document","state":"dirty","dev":"2049","id":"131075","len":"12","sha256":"d9a4c6676a62cb3b8ca0b8459ab341837cdba8543316c8574b454ccc24d4c690"}],"files":[],"installed":true,"state":"Done","created_at":"1798400000000","completed_at":"1798400000500","sha256":"9a7e1ee5deb3f43a740609f17f539d88dbd10ecee794a3d8fe5fb975f23c0bb5"}"#;

/// A held envelope over the ext4 folder's record: a witnessed private name owed, and two paths.
const HELD_PATHS: &str = r#"{"format":1,"open":{"format":1,"intent_id":"101112131415161718191a1b1c1d1e1f","order":"14","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131072","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"2"},"dst":{"dev":"2049","id":"2"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000009","probe_leaf":".chan-write-new-1f-000000000000000a","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":"2049","id":"131074","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"}],"files":[{"path":"notes/a.md","new_path":"archive/a.md","part":"lineage","before":{"len":"61","sha256":"bb1420d3a3ebb7082782253989d957b73188ce5ad250c9e1234bdb780d11e12a"},"after":{"len":"63","sha256":"082f0aafe452fd4c8666805f7fb2c0045e2d4f47d2a1e5a376bd1e246f897e74"},"old_token":null},{"path":"notes/a.md","new_path":"archive/a.md","part":"tail","before":{"len":"5","sha256":"72ff6b02949dad95006c343e3db3150090d3afb49f6bbdb92fdc17607997a85c"},"after":{"len":"5","sha256":"72ff6b02949dad95006c343e3db3150090d3afb49f6bbdb92fdc17607997a85c"},"old_token":null},{"path":"notes/a.md","new_path":"archive/a.md","part":"document","before":{"len":"38","sha256":"3a7848ccf9b880e1c0cde3ef9d476d298487b7bb4aefb139efa3e6b2b0e4c019"},"after":{"len":"40","sha256":"98ab54c65ff74a971fdec3ef6593864e8cd59c1f6e2ff6bb27e02ea74b31b7d7"},"old_token":"\"notes/a.md\""},{"path":"notes/a.md","new_path":"archive/a.md","part":"journal","before":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"after":{"len":"9","sha256":"9c015ac18bb70481f467bb1fadb4f9e6ee93a1c093f15839bb55b425d7cea994"},"old_token":null},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","part":"scene","before":{"len":"43","sha256":"b154844307a60e0e699cbc26442cf64367ffe6343502d16281894ceb5901cfa2"},"after":{"len":"45","sha256":"583e3a11dbea971e1ab85728ea3608f43ae16cbcdb90f4622c7f43d082b80307"},"old_token":"\"notes/b.excalidraw\""}],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"eca63d01233c525b50737e147b5cc4404e7a73bbe9faba61dd5ba148977ee6c3"},"private_pending":[{"path":".chan-write-new-1f-000000000000000a","role":"probe_leaf","witness":{"dev":"2049","id":"131200"}}],"paths":[{"path":"notes/a.md","new_path":"archive/a.md","phase":"retiring","draft":{"name":"a (recovered).md","id":"v1:7743ce348d9284d677a185f33295b92266cc435a5b5f775029b300066d26693a","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"}},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","phase":"pending","draft":null}],"sha256":"1b5212bf9d72fd891a9408f4bbd5ad70f16aad98093e5f357ba84e81f76809e9"}"#;

/// The one file's record with its digest right and no source for its document.
const OPEN_UNSOURCED: &str = r#"{"format":1,"intent_id":"a0a1a2a3a4a5a6a7a8a9aaabacadaeaf","order":"13","src":"notes/a.md","dst":"archive/a.md","kind":"file","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"131080"},"dst":{"dev":"2049","id":"131090"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000007","probe_leaf":".chan-write-new-1f-0000000000000008","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[],"files":[],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"729ca3f6aa17c7941bf161c3ed4a9b6a327dacf048ebcdf2d1f472644bb8e651"}"#;

pub(crate) const OPEN_FILE_ID: &str = "000102030405060708090a0b0c0d0e0f";
pub(crate) const OPEN_EXT4_ID: &str = "101112131415161718191a1b1c1d1e1f";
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
    refusal(decode(&respelled(literal, change)))
}

/// The same for the envelope `literal`, its open record's own digest taken
/// afresh as well.
fn refused_held(literal: &str, change: impl FnOnce(&mut HeldWire)) -> Option<&'static str> {
    refusal(decode_held(&respelled_held(literal, change)))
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
    let probe = ".chan-write-new-1f-000000000000000a";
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

/// Why a record is refused whose histories' root goes through a name that
/// is not its move's own.
const BETWEEN_ITS_OWN: &str =
    "the root of its histories goes through a name on its way that is not its move's own";

/// Why a record is refused whose histories' root goes through a name while
/// the root's two names are in two directories.
const BETWEEN_TWO_DIRECTORIES: &str = "the root of its histories goes through a name on its way \
                                       while its two names are in two directories";

/// Why a record is refused whose histories' root goes through a name while
/// its move declares no history.
const BETWEEN_NO_HISTORY: &str = "the root of its histories goes through a name on its way \
                                  while its move declares no history";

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
    let unsealed = "a private name is not the one its open record seals for its role";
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
            "a name beside is not one path component",
        ),
        (
            "a store name between beside the histories' two names",
            refused(OPEN_APFS, |wire| {
                wire.lineage_tmp = Some("notes.moving".to_string())
            }),
            BETWEEN_ITS_OWN,
        ),
        (
            "a store name between that is another move's",
            refused(OPEN_APFS, |wire| {
                wire.lineage_tmp = Some(format!("moves-tmp/{OPEN_FILE_ID}-root"))
            }),
            BETWEEN_ITS_OWN,
        ),
        (
            "a store name between that climbs",
            refused(OPEN_APFS, |wire| wire.lineage_tmp = Some("..".to_string())),
            BETWEEN_ITS_OWN,
        ),
        (
            "a store name between for histories in two directories",
            refused(OPEN_FILE, |wire| {
                wire.lineage_tmp = Some(format!("moves-tmp/{OPEN_FILE_ID}-root"))
            }),
            BETWEEN_TWO_DIRECTORIES,
        ),
        (
            "a store name between that is the source's histories' own",
            refused(OPEN_APFS, |wire| {
                wire.lineage_tmp = Some("lineage/d/notes".to_string())
            }),
            BETWEEN_ITS_OWN,
        ),
        (
            "a store name between that is the destination's histories' own",
            refused(OPEN_APFS, |wire| {
                wire.lineage_tmp = Some("lineage/d/Notes".to_string())
            }),
            BETWEEN_ITS_OWN,
        ),
        (
            "a store name between for a move that declares no history",
            refused(OPEN_APFS, |wire| {
                wire.moved_lineages.clear();
                let history =
                    |part: &PartWire| matches!(part.part, PartKind::Lineage | PartKind::Tail);
                wire.files.retain(|part| !history(part));
            }),
            BETWEEN_NO_HISTORY,
        ),
        (
            "a store name between for a move whose one part of a history is made a document's",
            refused(OPEN_APFS, |wire| {
                wire.moved_lineages.clear();
                let part = wire
                    .files
                    .iter_mut()
                    .find(|part| part.part == PartKind::Lineage);
                part.expect("the golden record has a history's part").part = PartKind::Document;
            }),
            BETWEEN_NO_HISTORY,
        ),
        (
            "an alias through no name",
            refused(OPEN_APFS, |wire| wire.aliases[2].tmp = String::new()),
            "an alias goes through a name on its way that is not its move's own",
        ),
        (
            "an alias through another alias's name",
            refused(OPEN_APFS, |wire| {
                wire.aliases[2].tmp = wire.aliases[1].tmp.clone();
            }),
            "an alias goes through a name on its way that is not its move's own",
        ),
        (
            "two aliases to one name",
            refused(OPEN_APFS, |wire| {
                wire.aliases[1].from = "v1/scenes/Notes/A.excalidraw.json".to_string();
                wire.aliases[1].to = wire.aliases[2].to.clone();
            }),
            "two aliases rename store entries to one name",
        ),
        (
            "an alias under the old name of one before it",
            refused(OPEN_APFS, |wire| {
                wire.aliases[2].from = "v1/scenes/notes/B.excalidraw.json".to_string();
                wire.aliases[2].to = "v1/scenes/notes/b.excalidraw.json".to_string();
            }),
            "an alias lies under the old name of an alias before it",
        ),
        (
            "an alias of an entry that holds no part of its move",
            refused(OPEN_APFS, |wire| {
                wire.aliases[0].from = "v1/documents/notes".to_string();
                wire.aliases[0].to = "v1/documents/Notes".to_string();
            }),
            "an alias renames a store entry where it stands that holds no part of its move",
        ),
        (
            "an alias above the destination's own name",
            refused(OPEN_APFS, |wire| {
                wire.aliases[0].from = "v1/Scenes".to_string();
                wire.aliases[0].to = "v1/scenes".to_string();
            }),
            "an alias renames a store entry where it stands that holds no part of its move",
        ),
        (
            "an alias of the root of the histories itself",
            refused(OPEN_APFS, |wire| {
                wire.aliases[0].from = "lineage/d/NOTES".to_string();
                wire.aliases[0].to = "lineage/d/Notes".to_string();
            }),
            "an alias renames a store entry where it stands that holds no part of its move",
        ),
        (
            "an alias above the root of the histories",
            refused(OPEN_APFS, |wire| {
                wire.aliases[0].from = "lineage/D".to_string();
                wire.aliases[0].to = "lineage/d".to_string();
            }),
            "an alias renames a store entry where it stands that holds no part of its move",
        ),
        (
            "an alias of a file's move to the directory above its record",
            refused(OPEN_FILE, |wire| {
                let record = wire_of(OPEN_EXT4).files.into_iter();
                wire.files = record
                    .filter(|part| part.part == PartKind::Document)
                    .collect();
                wire.aliases = vec![AliasWire {
                    from: "v1/documents/Archive".to_string(),
                    to: "v1/documents/archive".to_string(),
                    tmp: alias_tmp_of(&wire.intent_id, 0),
                }];
            }),
            "an alias renames a store entry where it stands that holds no part of its move",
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
            "a done record with a store name between",
            refused(DONE, |wire| {
                wire.lineage_tmp = Some(format!("moves-tmp/{DONE_ID}-root"))
            }),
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
            unsealed,
        ),
        (
            "a private name's path from the top",
            refused_held(HELD_DEBT, |wire| {
                wire.private_pending[0].path.insert(0, '/')
            }),
            unsealed,
        ),
        (
            "a private name's path that climbs",
            refused_held(HELD_DEBT, |wire| {
                wire.private_pending[0].path = format!("notes/../{}", made.as_deref().unwrap());
            }),
            unsealed,
        ),
        (
            "a private name owed in no writer's shape",
            refused_held(HELD_DEBT, |wire| {
                wire.private_pending[0].path = "notes/visible.md".to_string();
            }),
            unsealed,
        ),
        (
            "a probe name owed in no writer's shape",
            refused_held(HELD_PATHS, |wire| {
                wire.private_pending[0].path = "archive/visible.md".to_string();
            }),
            unsealed,
        ),
        (
            "a spare name owed in no writer's shape",
            refused_held(HELD_DEBT, |wire| {
                wire.private_pending[0].role = PrivateRole::CaseSpare;
                wire.private_pending[0].path = "notes/visible.md".to_string();
            }),
            unsealed,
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
            "a path held twice, each time to another place and phase",
            refused_held(HELD_PATHS, |wire| {
                let mut again = wire.paths[1].clone();
                again.new_path = "archive/c.excalidraw".to_string();
                again.phase = HeldPhase::Released;
                wire.paths.push(again);
            }),
            "a path is held twice",
        ),
        (
            "a private name owed twice, each time in another role",
            refused_held(HELD_PATHS, |wire| {
                let mut again = wire.private_pending[0].clone();
                again.role = PrivateRole::PrivateLeaf;
                again.witness = None;
                wire.private_pending.push(again);
            }),
            "a private name is owed twice",
        ),
        (
            "a pending path that records a draft",
            refused_held(HELD_PATHS, |wire| {
                wire.paths[1].draft = wire.paths[0].draft.clone();
            }),
            "a pending path records a draft",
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

    // A part that is a history's record or tail declares a history on its
    // own: with no moved lineage, the record still goes through its store
    // name between.
    for kind in [PartKind::Lineage, PartKind::Tail] {
        let decoded = refused(OPEN_APFS, |wire| {
            wire.moved_lineages.clear();
            let part = wire
                .files
                .iter_mut()
                .find(|part| part.part == PartKind::Lineage);
            part.expect("the golden record has a history's part").part = kind;
        });
        assert_eq!(
            decoded, None,
            "a store name between for a move whose one history is a part of kind {kind:?}"
        );
    }

    let beside = refused_held(HELD_DEBT, |wire| {
        wire.open.beside = Some("a copy.md".to_string());
        wire.private_pending[0].role = PrivateRole::Beside;
        wire.private_pending[0].path = "notes/a copy.md".to_string();
    });
    assert_eq!(beside, None, "a name owed beside is in no writer's shape");
}

/// The bytes of the record `literal` once `change` is made to its values
/// and its digest taken afresh.
fn respelled(literal: &str, change: impl FnOnce(&mut IntentWire)) -> Vec<u8> {
    let mut wire = wire_of(literal);
    change(&mut wire);
    resealed(wire)
}

/// The same for the envelope `literal`, its open record's own digest taken
/// afresh as well.
fn respelled_held(literal: &str, change: impl FnOnce(&mut HeldWire)) -> Vec<u8> {
    let mut wire: HeldWire = serde_json::from_str(literal).unwrap();
    change(&mut wire);
    wire.open.sha256 = digest_of(&IntentValues(&wire.open)).unwrap();
    wire.sha256 = digest_of(&HeldValues(&wire)).unwrap();
    encode(&wire).unwrap()
}

/// Assert that a store holding `bytes` alone, at `name`, answers nothing
/// from them: the file is named as unproved, and no intent, no held
/// envelope with the private names it owes, no uncertain record and no
/// mapping of a done move comes of it.
#[track_caller]
fn assert_proves_nothing(which: &str, name: &str, bytes: &[u8]) {
    let fixture = fixture(&[(name, bytes)]);
    let found = fixture.store.open_intents().unwrap();
    assert_eq!(found.unproved, [name], "{which}");
    assert_eq!(
        (ids(&found.intents), found.held.len(), ids(&found.uncertain)),
        (vec![], 0, vec![]),
        "{which}"
    );
    let mappings = fixture.store.done_mappings().unwrap();
    assert_eq!(mappings, [], "{which}: no mapping");
}

/// Assert that `bytes`, a record of a move with its digest right, are
/// refused for `why`, and that a store holding them at the name of their
/// intent answers nothing from them.
#[track_caller]
fn assert_no_record(which: &str, bytes: &[u8], why: &str) {
    assert_eq!(refusal(decode(bytes)), Some(why), "{which}");
    let wire: IntentWire = serde_json::from_slice(bytes).unwrap();
    assert_proves_nothing(which, &open_rel(&wire.intent_id), bytes);
}

/// The same for `bytes` that are a held envelope with both digests right.
#[track_caller]
fn assert_no_envelope(which: &str, bytes: &[u8], why: &str) {
    assert_eq!(refusal(decode_held(bytes)), Some(why), "{which}");
    let wire: HeldWire = serde_json::from_slice(bytes).unwrap();
    assert_proves_nothing(which, &held_rel(&wire.open.intent_id), bytes);
}

/// Every path a record holds is spelled as it is stored: its components
/// joined by `/`, none empty, `.` or `..`. A record with one path spelled
/// another way is refused though its digest is right, whichever path it
/// is, in an open record, a done one, the record an envelope holds and the
/// paths an envelope holds.
#[test]
fn a_record_spells_each_path_as_it_is_stored() {
    let why = "a path is not a relative path as it is stored";
    let records = [
        (
            "the source with a slash after it",
            respelled(OPEN_EXT4, |wire| wire.src.push('/')),
        ),
        (
            "the destination from the top",
            respelled(DONE, |wire| wire.dst.insert(0, '/')),
        ),
        (
            "a lineage's path that climbs",
            respelled(DONE, |wire| {
                wire.moved_lineages[0].path = "notes/../notes/a.md".to_string();
            }),
        ),
        (
            "a source's path through a dot",
            respelled(OPEN_EXT4, |wire| {
                wire.sources[0].path = "notes/./a.md".to_string();
            }),
        ),
        (
            "a part's path with an empty component",
            respelled(OPEN_EXT4, |wire| {
                wire.files[4].path = "notes//b.excalidraw".to_string();
            }),
        ),
        (
            "a store name an alias leaves, from the top",
            respelled(OPEN_APFS, |wire| wire.aliases[0].from.insert(0, '/')),
        ),
        (
            "a store name an alias takes, through a dot",
            respelled(OPEN_APFS, |wire| {
                wire.aliases[2].to = "v1/scenes/./Notes".to_string();
            }),
        ),
    ];
    for (which, bytes) in &records {
        assert_no_record(which, bytes, why);
    }
    let envelopes = [
        (
            "the record an envelope holds",
            respelled_held(HELD_DEBT, |wire| wire.open.dst.push('/')),
        ),
        (
            "a held path with a slash after it",
            respelled_held(HELD_PATHS, |wire| wire.paths[1].path.push('/')),
        ),
    ];
    for (which, bytes) in &envelopes {
        assert_no_envelope(which, bytes, why);
    }
}

/// A record takes each path it holds where it takes its entry: a file's own
/// path to the destination, and a path under a folder to the same path
/// under the destination. A done record whose lineage has any other new
/// path is refused though its digest is right, so it maps nothing; so is a
/// source or a store part sent elsewhere, a path that is not under the
/// moved entry, and a path an envelope holds. A folder's own path is held
/// as any path under it is. A store entry an alias renames stays where it
/// stands: an alias whose two names are in two directories, or are one
/// name, is refused as well.
#[test]
fn a_record_takes_each_path_where_it_takes_its_entry() {
    let why = "a new path is not its path with the source replaced by the destination";
    assert_no_record(
        "a done record's lineage sent elsewhere",
        &respelled(DONE, |wire| {
            wire.moved_lineages[1].new_path = "elsewhere/c.md".to_string();
        }),
        why,
    );
    let records = [
        (
            "a lineage's new path through a dot",
            respelled(DONE, |wire| {
                wire.moved_lineages[0].new_path = "archive/./a.md".to_string();
            }),
        ),
        (
            "a source sent elsewhere",
            respelled(DONE, |wire| {
                wire.sources[2].new_path = "elsewhere/c.md".to_string();
            }),
        ),
        (
            "a source left where it was",
            respelled(OPEN_EXT4, |wire| {
                wire.sources[1].new_path = wire.sources[1].path.clone();
            }),
        ),
        (
            "a store part sent elsewhere",
            respelled(OPEN_EXT4, |wire| {
                wire.files[0].new_path = "elsewhere/a.md".to_string();
            }),
        ),
        (
            "a store part of a path outside the moved folder",
            respelled(OPEN_EXT4, |wire| {
                wire.files[0].path = "other/a.md".to_string();
            }),
        ),
        (
            "a path that only begins as the moved folder's does",
            respelled(OPEN_EXT4, |wire| {
                wire.sources[1].path = "notesb.excalidraw".to_string();
            }),
        ),
        (
            "a file's record whose document is another file",
            respelled(OPEN_FILE, |wire| wire.src = "notes/b.md".to_string()),
        ),
        (
            "a file's record with paths under the file",
            respelled(OPEN_EXT4, |wire| wire.kind = EntryKind::File),
        ),
    ];
    for (which, bytes) in &records {
        assert_no_record(which, bytes, why);
    }
    let envelopes = [
        (
            "a held path sent elsewhere",
            respelled_held(HELD_PATHS, |wire| {
                wire.paths[0].new_path = "elsewhere/a.md".to_string();
            }),
        ),
        (
            "a held path outside the moved folder",
            respelled_held(HELD_PATHS, |wire| {
                wire.paths[1].path = "other/b.excalidraw".to_string();
            }),
        ),
        (
            "a lineage sent elsewhere in the record an envelope holds",
            respelled_held(HELD_PATHS, |wire| {
                wire.open.moved_lineages[0].new_path = "elsewhere/a.md".to_string();
            }),
        ),
    ];
    for (which, bytes) in &envelopes {
        assert_no_envelope(which, bytes, why);
    }

    let folder = refused_held(HELD_PATHS, |wire| {
        wire.paths.push(HeldPathWire {
            path: wire.open.src.clone(),
            new_path: wire.open.dst.clone(),
            phase: HeldPhase::Pending,
            draft: None,
        });
    });
    assert_eq!(folder, None, "the moved folder's own path is held");

    let renamed = "an alias's two names are not two names in one directory";
    let aliases = [
        (
            "a store entry an alias takes to another directory",
            respelled(OPEN_APFS, |wire| {
                wire.aliases[0].to = "lineage/d/Notes".to_string();
            }),
        ),
        (
            "a store entry an alias leaves under its own name",
            respelled(OPEN_APFS, |wire| {
                wire.aliases[0].to = wire.aliases[0].from.clone();
            }),
        ),
    ];
    for (which, bytes) in &aliases {
        assert_no_record(which, bytes, renamed);
    }
}

/// What a record seals of a file is joined to what it moves by more than
/// the path: the source of a moved lineage is a document, and the source of
/// a moved drawing is a drawing. A record that sources either by the other
/// kind is refused though its digest is right.
#[test]
fn a_lineage_is_sourced_by_a_document_and_a_scene_by_a_drawing() {
    let lineage = "a moved lineage's source is not a document";
    let drawing = "a moved drawing's source is not a drawing";
    let records = [
        (
            "a done record's lineage sourced by a drawing",
            respelled(DONE, |wire| wire.sources[0].kind = SourceKind::Drawing),
            lineage,
        ),
        (
            "an open record's lineage sourced by a drawing",
            respelled(OPEN_FILE, |wire| wire.sources[0].kind = SourceKind::Drawing),
            lineage,
        ),
        (
            "a scene sourced by a document",
            respelled(OPEN_EXT4, |wire| {
                wire.sources[1].kind = SourceKind::Document
            }),
            drawing,
        ),
    ];
    for (which, bytes, why) in &records {
        assert_no_record(which, bytes, why);
    }
    assert_no_envelope(
        "a scene sourced by a document in the record an envelope holds",
        &respelled_held(HELD_PATHS, |wire| {
            wire.open.sources[1].kind = SourceKind::Document;
        }),
        drawing,
    );
}

/// An envelope owes only the private names its open record seals, each
/// under the role and at the path the record gives it: the private name,
/// the spare and the name beside in the folder of the source, the probe
/// name in the folder of the destination. A name the record never sealed,
/// a sealed name under another role or in another folder, and a role the
/// record seals no name for are refused though both digests are right, and
/// such an envelope is not written either.
#[test]
fn an_envelope_owes_only_the_private_names_its_open_record_seals() {
    let why = "a private name is not the one its open record seals for its role";
    let unsealed = "notes/.chan-write-new-1f-00000000000000ff";
    let envelopes = [
        (
            "a name its open record never sealed",
            respelled_held(HELD_DEBT, |wire| {
                wire.private_pending[0].path = unsealed.to_string();
            }),
        ),
        (
            "the private name in the folder of the destination",
            respelled_held(HELD_DEBT, |wire| {
                wire.private_pending[0].path =
                    "archive/.chan-write-new-1f-0000000000000007".to_string();
            }),
        ),
        (
            "the private name owed as the probe",
            respelled_held(HELD_DEBT, |wire| {
                wire.private_pending[0].role = PrivateRole::ProbeLeaf;
            }),
        ),
        (
            "the private name owed as a spare the record does not seal",
            respelled_held(HELD_DEBT, |wire| {
                wire.private_pending[0].role = PrivateRole::CaseSpare;
            }),
        ),
        (
            "the private name owed as a name beside the record does not seal",
            respelled_held(HELD_DEBT, |wire| {
                wire.private_pending[0].role = PrivateRole::Beside;
            }),
        ),
        (
            "the probe name in a folder, its destination's folder being the root",
            respelled_held(HELD_PATHS, |wire| {
                wire.private_pending[0].path = format!("archive/{PROBE_PATH}");
            }),
        ),
    ];
    for (which, bytes) in &envelopes {
        assert_no_envelope(which, bytes, why);
    }

    let both = refused_held(HELD_DEBT, |wire| {
        wire.private_pending.push(DebtWire {
            path: "archive/.chan-write-new-1f-0000000000000008".to_string(),
            role: PrivateRole::ProbeLeaf,
            witness: None,
        });
    });
    assert_eq!(both, None, "the probe name in the destination's folder");
    let spare = refused_held(HELD_DEBT, |wire| {
        wire.open.case_spare = Some(SpareWire {
            leaf: ".chan-write-new-1f-0000000000000009".to_string(),
            witness: None,
        });
        wire.private_pending[0].role = PrivateRole::CaseSpare;
        wire.private_pending[0].path = "notes/.chan-write-new-1f-0000000000000009".to_string();
    });
    assert_eq!(spare, None, "the spare in the source's folder");

    let open = open_rel(OPEN_FILE_ID);
    let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
    let debt = PrivateDebt::unproved(unsealed.to_string(), PrivateRole::PrivateLeaf);
    let outcome = fixture.store.hold(&record(OPEN_FILE), &[], &[debt]);
    assert!(
        matches!(&outcome, Outcome::NotDone(ChanError::Io(said)) if said.ends_with(why)),
        "{outcome:?}"
    );
    assert_eq!(names(&fixture, "moves-held"), [""; 0], "nothing is written");
}

/// A record names the volume it was written on as its file system does: an
/// ext4 or a btrfs one by a file system id with a word that is not zero, an
/// apfs one by a uuid in its five groups and by no subvolume, an ntfs one
/// by a volume guid, and a record with inodes by none that is zero. A
/// record that leaves its volume unnamed is refused though its digest is
/// right, and so is one of a file system no move is recorded on.
#[test]
fn a_record_names_its_volume_as_its_file_system_does() {
    let zero = || ["0".to_string(), "0".to_string()];
    let no_fsid = "an ext4 or btrfs volume is named by no fsid";
    let zero_fsid = "an fsid is zero in both its words";
    let no_inode = "an inode of its identity is zero";
    let unknown = "its file system is not one of its identity's shape";
    let records = [
        (
            "ext4 with no fsid",
            respelled(OPEN_FILE, |wire| unix(wire).volume.fsid = None),
            no_fsid,
        ),
        (
            "ext4 with both words of its fsid zero",
            respelled(OPEN_FILE, |wire| *fsid(wire) = zero()),
            zero_fsid,
        ),
        (
            "btrfs with no fsid",
            respelled(OPEN_BTRFS, |wire| unix(wire).volume.fsid = None),
            no_fsid,
        ),
        (
            "btrfs with both words of its fsid zero",
            respelled(OPEN_BTRFS, |wire| *fsid(wire) = zero()),
            zero_fsid,
        ),
        (
            "a done record with no fsid",
            respelled(DONE, |wire| unix(wire).volume.fsid = None),
            no_fsid,
        ),
        (
            "apfs with no uuid",
            respelled(OPEN_APFS, |wire| unix(wire).volume.uuid = None),
            "an apfs volume is named by no uuid",
        ),
        (
            "apfs with a uuid in capitals",
            respelled(OPEN_APFS, |wire| {
                let uuid = unix(wire).volume.uuid.as_mut().unwrap();
                *uuid = uuid.to_uppercase();
            }),
            "a uuid is not 32 lowercase hex digits in its five groups",
        ),
        (
            "apfs with a uuid in one group",
            respelled(OPEN_APFS, |wire| {
                let uuid = unix(wire).volume.uuid.as_mut().unwrap();
                *uuid = uuid.replace('-', "");
            }),
            "a uuid is not 32 lowercase hex digits in its five groups",
        ),
        (
            "apfs with a subvolume",
            respelled(OPEN_APFS, |wire| unix(wire).subvol = Some(5)),
            "an apfs volume has a subvolume",
        ),
        (
            "ntfs with an empty guid",
            respelled(OPEN_NTFS, |wire| windows(wire).volume_guid.clear()),
            "an ntfs volume is named by no guid",
        ),
        (
            "a root inode of zero",
            respelled(OPEN_FILE, |wire| unix(wire).root_ino = 0),
            no_inode,
        ),
        (
            "an inode of zero",
            respelled(OPEN_BTRFS, |wire| unix(wire).ino = 0),
            no_inode,
        ),
        (
            "a file system of the first shape that no move is recorded on",
            respelled(OPEN_FILE, |wire| unix(wire).fs = "xfs".to_string()),
            unknown,
        ),
        (
            "a file system of the second shape that no move is recorded on",
            respelled(OPEN_NTFS, |wire| windows(wire).fs = "refs".to_string()),
            unknown,
        ),
    ];
    for (which, bytes, why) in &records {
        assert_no_record(which, bytes, why);
    }
    assert_no_envelope(
        "the record an envelope holds, with no fsid",
        &respelled_held(HELD_PATHS, |wire| {
            let IdentityWire::Unix(identity) = &mut wire.open.src_identity else {
                panic!("the envelope's record is of the other shape");
            };
            identity.volume.fsid = None;
        }),
        no_fsid,
    );

    let one_word = refused(OPEN_FILE, |wire| fsid(wire)[1] = "0".to_string());
    assert_eq!(one_word, None, "an fsid with one word that is not zero");
    let no_subvol = refused(OPEN_BTRFS, |wire| unix(wire).subvol = None);
    assert_eq!(no_subvol, None, "btrfs with no subvolume answered");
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
            matches!(answers[0], Outcome::Done(_)),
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

// ---- the store's writes and removals

/// The private name the golden envelope of the file's move records.
const DEBT_PATH: &str = "notes/.chan-write-new-1f-0000000000000007";

fn open_rel(id: &str) -> String {
    format!("moves/{id}.json")
}

fn held_rel(id: &str) -> String {
    format!("moves-held/{id}.json")
}

/// The debt the golden envelope of the file's move holds.
fn debt() -> PrivateDebt {
    PrivateDebt::unproved(DEBT_PATH.to_string(), PrivateRole::PrivateLeaf)
}

/// What a call answered once it is done; any other answer fails the test at
/// the caller's line.
#[track_caller]
fn assert_done<T: std::fmt::Debug>(outcome: Outcome<T>) -> T {
    match outcome {
        Outcome::Done(value) => value,
        other => panic!("the call is not done: {other:?}"),
    }
}

/// The names in the store's directory `dir`, sorted; none where it is
/// absent.
fn names(fixture: &Fixture, dir: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(fixture.records.root().join(dir)) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// What the store's file `rel` holds, or `None` where nothing has the name.
fn bytes_at(fixture: &Fixture, rel: &str) -> Option<Vec<u8>> {
    match std::fs::read(fixture.records.root().join(rel)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => panic!("reading {rel}: {error}"),
    }
}

/// Everything reached under the fixture's store from here on.
fn logged(fixture: &Fixture) -> move_hooks::Log {
    move_hooks::log(&[fixture.records.root()])
}

fn stage(stage: Stage, item: &str) -> (Point, String) {
    (Point::Store(stage), item.to_string())
}

/// The entries of `log` that are stages among `stages` or a durable step, in
/// sequence.
fn kept(log: &move_hooks::Log, stages: &[Stage]) -> Vec<(Point, String)> {
    let keep = |point: &Point| match point {
        Point::Store(stage) => stages.contains(stage),
        Point::Durable(_) => true,
        _ => false,
    };
    let entries = log.entries().into_iter();
    entries.filter(|(point, _)| keep(point)).collect()
}

/// The stages of an exclusive creation, with those of the walk that makes
/// its directory.
const CREATION: [Stage; 7] = [
    Stage::WalkMkdir,
    Stage::WalkSync,
    Stage::NewTempSync,
    Stage::NewPublish,
    Stage::NewDirSync,
    Stage::NewClimbSync,
    Stage::NewEnd,
];

/// The stages of a proof.
const PROOF: [Stage; 5] = [
    Stage::ProveRead,
    Stage::ProveFileSync,
    Stage::ProveDirSync,
    Stage::ProveClimbSync,
    Stage::ProveEnd,
];

/// The stages of a checked removal.
const REMOVAL: [Stage; 3] = [Stage::DropReread, Stage::Unlink, Stage::UnlinkDirSync];

/// The bytes of the golden open record of the file's move once `change` is
/// made to its values and its digest taken afresh: another record of the
/// same move, which must decode.
fn amended(change: impl FnOnce(&mut IntentWire)) -> Vec<u8> {
    let mut wire = wire_of(OPEN_FILE);
    change(&mut wire);
    let bytes = resealed(wire);
    assert_eq!(refusal(decode(&bytes)), None, "the amended record decodes");
    bytes
}

/// The open record of the file's move as another owner amended it, as long
/// as the golden one, so that only its bytes tell the two apart.
fn amended_open() -> Vec<u8> {
    let amended = amended(|wire| wire.created_at += 1);
    assert_eq!(amended.len(), OPEN_FILE.len());
    amended
}

/// The done record of the file's move.
fn done_of_open() -> Vec<u8> {
    amended(|wire| {
        let source = wire.sources[0].clone();
        wire.moved_lineages[0].landed = Some(LandedWire {
            id: source.id,
            len: source.len,
            sha256: source.sha256,
            version: None,
        });
        wire.private_leaf = None;
        wire.probe_leaf = None;
        wire.installed = true;
        wire.state = IntentState::Done;
        wire.completed_at = Some(1_798_400_000_500);
    })
}

/// The golden envelope with paths once `change` is made to its values and
/// its digest taken afresh, which must decode.
fn held_with(change: impl FnOnce(&mut HeldWire)) -> HeldMove {
    let mut wire: HeldWire = serde_json::from_str(HELD_PATHS).unwrap();
    change(&mut wire);
    wire.sha256 = digest_of(&HeldValues(&wire)).unwrap();
    match decode_held(&encode(&wire).unwrap()) {
        Decoded::Record(held) => held,
        Decoded::Malformed(why) => panic!("the changed envelope is malformed: {why}"),
    }
}

/// A record is created only at a name that holds nothing. A file another
/// program puts at the name after the store looked at it, while the record
/// is still in its temporary, refuses the creation at the call that gives
/// the name: the file keeps its bytes and the temporary is removed. A name
/// found taken is refused before anything is staged, whatever holds it, and
/// so is a record over the store's bound.
#[test]
fn a_new_record_never_replaces_a_name_that_exists() {
    let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let intent = record(OPEN_FILE);

    {
        let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
        let (root, planted) = (
            fixture.records.root().to_path_buf(),
            fixture.records.root().join(&held),
        );
        let _planting = move_hooks::observe(move |reached| {
            if reached.scope == root && reached.point == Point::Store(Stage::NewTempSync) {
                std::fs::write(&planted, b"another program's")?;
            }
            Ok(())
        });
        let log = logged(&fixture);
        let outcome = fixture.store.hold(&intent, &[], &[debt()]);
        assert!(
            matches!(outcome, Outcome::NotDone(ChanError::PathAlreadyExists(_))),
            "a file put at the name while the record is staged: {outcome:?}"
        );
        assert_eq!(
            bytes_at(&fixture, &held).as_deref(),
            Some(&b"another program's"[..])
        );
        assert_eq!(
            names(&fixture, "moves-held"),
            [format!("{OPEN_FILE_ID}.json")]
        );
        let reached = kept(&log, &CREATION[2..]);
        let expected = [
            stage(Stage::NewTempSync, &held),
            stage(Stage::NewPublish, &held),
        ];
        assert_eq!(reached, expected, "nothing follows the refusal");
    }

    {
        let fixture = fixture(&[(&open, OPEN_FILE.as_bytes()), (&held, b"another program's")]);
        let log = logged(&fixture);
        let outcome = fixture.store.hold(&intent, &[], &[debt()]);
        assert!(
            matches!(
                outcome,
                Outcome::NotDone(ChanError::WriteConflict {
                    current_mtime_ns: None
                })
            ),
            "a file at the name before the call: {outcome:?}"
        );
        assert_eq!(
            bytes_at(&fixture, &held).as_deref(),
            Some(&b"another program's"[..])
        );
        assert_eq!(
            names(&fixture, "moves-held"),
            [format!("{OPEN_FILE_ID}.json")]
        );
        assert_eq!(kept(&log, &CREATION), [], "nothing is staged");
    }

    // The creation itself, with no read ahead of it.
    let fixture = fixture(&[("moves-held/taken.json", b"another program's")]);
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        "nowhere",
        fixture.records.root().join("moves-held/link.json"),
    )
    .unwrap();
    let taken: &[&str] = if cfg!(unix) {
        &["moves-held/taken.json", "moves-held/link.json"]
    } else {
        &["moves-held/taken.json"]
    };
    let before = names(&fixture, "moves-held");
    for rel in taken {
        let log = logged(&fixture);
        let outcome = fixture.records.publish_exclusive(rel, HELD_DEBT.as_bytes());
        assert!(
            matches!(outcome, Outcome::NotDone(ChanError::PathAlreadyExists(_))),
            "{rel}: {outcome:?}"
        );
        assert_eq!(kept(&log, &CREATION[2..]), [], "{rel}: nothing is staged");
        assert_eq!(names(&fixture, "moves-held"), before, "{rel}");
    }
    assert_eq!(
        bytes_at(&fixture, "moves-held/taken.json").as_deref(),
        Some(&b"another program's"[..])
    );

    let over = vec![b'x'; usize::try_from(RECOVERY_RECORD_LIMIT).unwrap() + 1];
    let log = logged(&fixture);
    let outcome = fixture
        .records
        .publish_exclusive("moves-held/over.json", &over);
    assert!(
        matches!(outcome, Outcome::NotDone(ChanError::WriteTooLarge { .. })),
        "a record over the bound: {outcome:?}"
    );
    assert_eq!(kept(&log, &CREATION[2..]), [], "nothing is staged");
    assert_eq!(names(&fixture, "moves-held"), before);
}

/// A record is done only once it is durable up to the store's root: its
/// directory made and synced in the root, its bytes synced in a temporary,
/// the name given, then the directory and the root synced, and the name read
/// back. On Unix each of those three syncs is seen to be made, in its place
/// between the stages. The envelope written is, byte for byte, the one its
/// values encode to, and the step named durable is the one the envelope is:
/// a debt where it holds no path, a held decision where it does.
#[test]
fn a_new_record_is_synced_up_to_the_store_before_it_is_done() {
    let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
    let root = fixture.records.root().to_path_buf();

    // The stages reached and, between them, each sync under this store
    // that the durability seam shows: of a temporary in the record's
    // directory, of that directory, and of the store's root.
    let reached = Arc::new(Mutex::new(Vec::<String>::new()));
    let _stages = move_hooks::observe({
        let (reached, root) = (Arc::clone(&reached), root.clone());
        move |at| {
            let creation = matches!(at.point, Point::Store(stage) if CREATION.contains(&stage));
            if at.scope == root && (creation || matches!(at.point, Point::Durable(_))) {
                let entry = format!("{:?} {}", at.point, at.item);
                reached.lock().unwrap().push(entry);
            }
            Ok(())
        }
    });
    #[cfg(unix)]
    let _syncs = {
        use crate::fs_ops::durability_hooks::{self, Node, Op};
        let (reached, root) = (Arc::clone(&reached), root.clone());
        durability_hooks::observe(move |op| {
            let dir = root.join("moves-held");
            let is = |path: &std::path::Path, node: &Node| {
                durability_hooks::node(path).is_ok_and(|at| at == *node)
            };
            let temporary = |node: &Node| {
                let made = std::fs::read_dir(&dir).into_iter().flatten().flatten();
                made.map(|entry| entry.file_name())
                    .filter(|name| name.to_str().is_some_and(fs_ops::is_made_temp_name))
                    .any(|name| is(&dir.join(name), node))
            };
            let synced = match op {
                Op::SyncDir(node) if is(&root, node) => "the root synced",
                Op::SyncDir(node) if is(&dir, node) => "the directory synced",
                Op::SyncFile(node) if temporary(node) => "the temporary synced",
                _ => return Ok(()),
            };
            reached.lock().unwrap().push(synced.to_string());
            Ok(())
        })
    };

    let written = assert_done(fixture.store.hold(&record(OPEN_FILE), &[], &[debt()]));

    let mut expected = vec![
        "Store(WalkMkdir) moves-held".to_string(),
        "Store(WalkSync) ".to_string(),
        format!("Store(NewTempSync) {held}"),
        "the temporary synced".to_string(),
        format!("Store(NewPublish) {held}"),
        format!("Store(NewDirSync) {held}"),
        "the directory synced".to_string(),
        format!("Store(NewClimbSync) {held}"),
        "the root synced".to_string(),
        format!("Store(NewEnd) {held}"),
        format!("Durable(DebtRecorded) {held}"),
    ];
    if !cfg!(unix) {
        expected.retain(|entry| !entry.ends_with(" synced"));
    }
    assert_eq!(*reached.lock().unwrap(), expected);
    assert_eq!(written, envelope(HELD_DEBT));
    assert_eq!(
        bytes_at(&fixture, &held).as_deref(),
        Some(HELD_DEBT.as_bytes())
    );
    assert_eq!(
        names(&fixture, "moves-held"),
        [format!("{OPEN_FILE_ID}.json")]
    );

    // An envelope with paths, a draft and a witnessed debt among them.
    let (open, held) = (open_rel(OPEN_EXT4_ID), held_rel(OPEN_EXT4_ID));
    seed(&fixture.records, &open, OPEN_EXT4.as_bytes());
    let golden = envelope(HELD_PATHS);
    let log = logged(&fixture);
    let written = assert_done(
        fixture
            .store
            .hold(golden.open(), golden.paths(), golden.debts()),
    );
    let expected = [
        stage(Stage::NewTempSync, &held),
        stage(Stage::NewPublish, &held),
        stage(Stage::NewDirSync, &held),
        stage(Stage::NewClimbSync, &held),
        stage(Stage::NewEnd, &held),
        (Point::Durable(Transition::Held), held.clone()),
    ];
    assert_eq!(kept(&log, &CREATION), expected, "its directory is there");
    assert_eq!(written, golden);
    assert_eq!(
        bytes_at(&fixture, &held).as_deref(),
        Some(HELD_PATHS.as_bytes())
    );
}

/// A record whose creation failed after its name was given is not done, and
/// being readable does not make it so: the same call again answers from a
/// fresh barrier alone, unknown while that barrier fails and done once it
/// has run whole. A record this store brought to done pays no second
/// barrier.
#[test]
fn a_record_whose_barrier_failed_is_done_only_after_a_fresh_one() {
    let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
    let root = fixture.records.root().to_path_buf();
    let intent = record(OPEN_FILE);

    {
        let _failing = move_hooks::fail_at(&root, &held, Point::Store(Stage::NewDirSync), 1);
        let outcome = fixture.store.hold(&intent, &[], &[debt()]);
        assert!(
            matches!(outcome, Outcome::Unknown(_)),
            "the directory's sync failed: {outcome:?}"
        );
        assert_eq!(
            bytes_at(&fixture, &held).as_deref(),
            Some(HELD_DEBT.as_bytes()),
            "the record is readable"
        );
    }

    {
        let _failing =
            move_hooks::fail_at(&root, "moves-held", Point::Store(Stage::ProveDirSync), 1);
        let log = logged(&fixture);
        let outcome = fixture.store.hold(&intent, &[], &[debt()]);
        assert!(
            matches!(outcome, Outcome::Unknown(_)),
            "found written, its barrier failing: {outcome:?}"
        );
        assert_eq!(kept(&log, &CREATION), [], "nothing is written again");
    }

    {
        let log = logged(&fixture);
        let written = assert_done(fixture.store.hold(&intent, &[], &[debt()]));
        assert_eq!(written, envelope(HELD_DEBT));
        let mut stages = CREATION.to_vec();
        stages.extend(PROOF);
        let expected = [
            stage(Stage::ProveRead, &held),
            stage(Stage::ProveFileSync, &held),
            stage(Stage::ProveDirSync, "moves-held"),
            stage(Stage::ProveClimbSync, "moves-held"),
            stage(Stage::ProveEnd, &held),
            (Point::Durable(Transition::DebtRecorded), held.clone()),
        ];
        assert_eq!(kept(&log, &stages), expected);
    }

    let log = logged(&fixture);
    assert_done(fixture.store.hold(&intent, &[], &[debt()]));
    let mut stages = CREATION.to_vec();
    stages.extend(PROOF);
    let expected = [(Point::Durable(Transition::DebtRecorded), held.clone())];
    assert_eq!(kept(&log, &stages), expected, "proved once already");

    // A creation that ran whole is remembered as well.
    let fixture = self::fixture(&[(&open, OPEN_FILE.as_bytes())]);
    assert_done(fixture.store.hold(&intent, &[], &[debt()]));
    let log = logged(&fixture);
    assert_done(fixture.store.hold(&intent, &[], &[debt()]));
    assert_eq!(kept(&log, &stages), expected, "created by this store");
}

/// An open record is removed only once the held envelope beside it is
/// known durable: one that is merely there, as a process that died left it,
/// keeps the open record until a barrier has proved it. With none beside
/// it, the open record goes, and only its own directory is synced.
#[test]
fn an_open_goes_only_after_its_decision_is_proved() {
    let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let intent = record(OPEN_FILE);
    let removal = [
        stage(Stage::DropReread, &open),
        stage(Stage::Unlink, &open),
        stage(Stage::UnlinkDirSync, "moves"),
        (Point::Durable(Transition::OpenRemoved), open.clone()),
    ];

    let fixture = fixture(&[(&open, OPEN_FILE.as_bytes()), (&held, HELD_DEBT.as_bytes())]);
    {
        let log = logged(&fixture);
        let outcome = fixture.store.remove_open(&intent);
        assert!(
            matches!(outcome, Outcome::NotDone(_)),
            "an envelope that nothing proved: {outcome:?}"
        );
        assert_eq!(
            bytes_at(&fixture, &open).as_deref(),
            Some(OPEN_FILE.as_bytes())
        );
        assert_eq!(kept(&log, &REMOVAL), [], "nothing is removed or synced");
    }
    let found = fixture.store.open_intents().unwrap();
    assert_eq!(found.held, [envelope(HELD_DEBT)], "the envelope is proved");
    {
        let log = logged(&fixture);
        assert_done(fixture.store.remove_open(&intent));
        assert_eq!(bytes_at(&fixture, &open), None);
        assert_eq!(kept(&log, &REMOVAL), removal);
        assert_eq!(
            bytes_at(&fixture, &held).as_deref(),
            Some(HELD_DEBT.as_bytes())
        );
    }

    // Anything else at the envelope's name holds the open record as well.
    let fixture = self::fixture(&[(&open, OPEN_FILE.as_bytes()), (&held, b"no record")]);
    let outcome = fixture.store.remove_open(&intent);
    assert!(matches!(outcome, Outcome::NotDone(_)), "{outcome:?}");
    assert_eq!(
        bytes_at(&fixture, &open).as_deref(),
        Some(OPEN_FILE.as_bytes())
    );

    let fixture = self::fixture(&[(&open, OPEN_FILE.as_bytes())]);
    let log = logged(&fixture);
    assert_done(fixture.store.remove_open(&intent));
    assert_eq!(bytes_at(&fixture, &open), None);
    assert_eq!(kept(&log, &REMOVAL), removal, "moves/ alone is synced");
}

/// An open record is removed only while its name holds the very bytes its
/// owner holds: a done record of the same move, and the open record as
/// another owner amended it, stay, with no unlink issued. A name that
/// already holds nothing is done once its directory is synced.
#[test]
fn an_open_is_removed_only_while_it_holds_its_owners_bytes() {
    let open = open_rel(OPEN_FILE_ID);
    let intent = record(OPEN_FILE);

    for (what, other) in [
        ("a done record of the move", done_of_open()),
        ("the open record amended", amended_open()),
    ] {
        let fixture = fixture(&[(&open, &other)]);
        let log = logged(&fixture);
        let outcome = fixture.store.remove_open(&intent);
        assert!(
            matches!(
                outcome,
                Outcome::NotDone(ChanError::WriteConflict {
                    current_mtime_ns: None
                })
            ),
            "{what}: {outcome:?}"
        );
        assert_eq!(bytes_at(&fixture, &open), Some(other), "{what}");
        let expected = [stage(Stage::DropReread, &open)];
        assert_eq!(kept(&log, &REMOVAL), expected, "{what}: no unlink");
    }

    let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
    {
        let log = logged(&fixture);
        assert_done(fixture.store.remove_open(&intent));
        assert_eq!(bytes_at(&fixture, &open), None);
        let expected = [
            stage(Stage::DropReread, &open),
            stage(Stage::Unlink, &open),
            stage(Stage::UnlinkDirSync, "moves"),
            (Point::Durable(Transition::OpenRemoved), open.clone()),
        ];
        assert_eq!(kept(&log, &REMOVAL), expected);
    }

    let log = logged(&fixture);
    assert_done(fixture.store.remove_open(&intent));
    let expected = [
        stage(Stage::DropReread, &open),
        stage(Stage::UnlinkDirSync, "moves"),
        (Point::Durable(Transition::OpenRemoved), open.clone()),
    ];
    assert_eq!(kept(&log, &REMOVAL), expected, "an absent name is synced");
}

/// A done record is kept for seven days from its move's completion and is
/// removed at the first prune from then on. One whose completion is ahead
/// of the clock is kept however far ahead, and an open record is never
/// pruned.
#[test]
fn a_done_is_pruned_seven_days_after_it_completed_and_never_before() {
    const COMPLETED_AT: u64 = 1_798_400_000_500;
    const DAY: u64 = 24 * 60 * 60 * 1000;
    let (done, open) = (open_rel(DONE_ID), open_rel(OPEN_FILE_ID));
    let fixture = fixture(&[(&done, DONE.as_bytes()), (&open, OPEN_FILE.as_bytes())]);
    let clock = |millis: u64| UNIX_EPOCH + Duration::from_millis(millis);

    let kept_at = [
        ("a millisecond before it completed", COMPLETED_AT - 1),
        ("long before it completed", 0),
        ("as it completed", COMPLETED_AT),
        ("six days on", COMPLETED_AT + 6 * DAY),
        (
            "a millisecond short of seven days",
            COMPLETED_AT + 7 * DAY - 1,
        ),
    ];
    for (when, now) in kept_at {
        let log = logged(&fixture);
        let pruned = assert_done(fixture.store.prune_done(clock(now)));
        assert_eq!(pruned, 0, "{when}");
        assert_eq!(
            bytes_at(&fixture, &done).as_deref(),
            Some(DONE.as_bytes()),
            "{when}"
        );
        assert_eq!(
            kept(&log, &REMOVAL),
            [stage(Stage::UnlinkDirSync, "moves")],
            "{when}: nothing is removed, and the directory is synced"
        );
    }

    let log = logged(&fixture);
    let pruned = assert_done(fixture.store.prune_done(clock(COMPLETED_AT + 7 * DAY)));
    assert_eq!(pruned, 1, "seven days on");
    assert_eq!(bytes_at(&fixture, &done), None);
    let expected = [
        stage(Stage::DropReread, &done),
        stage(Stage::Unlink, &done),
        stage(Stage::UnlinkDirSync, "moves"),
        (Point::Durable(Transition::DonePruned), done.clone()),
    ];
    assert_eq!(kept(&log, &REMOVAL), expected);
    assert_eq!(
        bytes_at(&fixture, &open).as_deref(),
        Some(OPEN_FILE.as_bytes()),
        "an open record is not pruned"
    );
    let pruned = assert_done(fixture.store.prune_done(clock(COMPLETED_AT + 8 * DAY)));
    assert_eq!(pruned, 0, "nothing is left to prune");

    // A record written over after the prune read it is another owner's and
    // stays; the answer says whether the call removed anything.
    let earlier = open_rel(OPEN_FILE_ID);
    let both = [
        (earlier.as_str(), done_of_open()),
        (done.as_str(), DONE.into()),
    ];
    for (due, removes_one) in [(&both[1..], false), (&both[..], true)] {
        let due: Vec<(&str, &[u8])> = due.iter().map(|(rel, bytes)| (*rel, &bytes[..])).collect();
        let fixture = self::fixture(&due);
        let _rewriting = move_hooks::observe({
            let (root, item) = (fixture.records.root().to_path_buf(), done.clone());
            move |reached| {
                let reread = reached.point == Point::Store(Stage::DropReread);
                if reached.scope == root && reached.item == item && reread {
                    std::fs::write(root.join(&item), b"another owner's")?;
                }
                Ok(())
            }
        });
        let outcome = fixture.store.prune_done(clock(COMPLETED_AT + 7 * DAY));
        let answered = (
            matches!(outcome, Outcome::NotDone(ChanError::WriteConflict { .. })),
            matches!(outcome, Outcome::Unknown(ChanError::WriteConflict { .. })),
        );
        assert_eq!(answered, (!removes_one, removes_one), "{outcome:?}");
        assert_eq!(
            bytes_at(&fixture, &done).as_deref(),
            Some(&b"another owner's"[..])
        );
        assert_eq!(names(&fixture, "moves"), [format!("{DONE_ID}.json")]);
    }
}

/// A held envelope is written only beside the open record it holds: the
/// record's name is read first and must hold that record's very bytes.
/// Another amendment of the record, a done record of the move and an absent
/// name all refuse, with nothing written, not a directory. Written, the
/// envelope holds the bytes that stand beside it.
#[test]
fn a_decision_embeds_only_the_open_that_stands_beside_it() {
    let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let intent = record(OPEN_FILE);

    let beside: [(&str, Option<Vec<u8>>); 4] = [
        ("the open record amended", Some(amended_open())),
        ("a done record of the move", Some(done_of_open())),
        ("no record", Some(b"no record".to_vec())),
        ("nothing", None),
    ];
    for (what, other) in beside {
        let fixture = match &other {
            Some(other) => fixture(&[(&open, other)]),
            None => fixture(&[]),
        };
        let log = logged(&fixture);
        let outcome = fixture.store.hold(&intent, &[], &[debt()]);
        assert!(
            matches!(outcome, Outcome::NotDone(_)),
            "{what} beside it: {outcome:?}"
        );
        assert_eq!(bytes_at(&fixture, &held), None, "{what}");
        assert_eq!(names(&fixture, "moves-held"), [""; 0], "{what}");
        assert_eq!(kept(&log, &CREATION), [], "{what}: nothing is written");
        assert_eq!(bytes_at(&fixture, &open), other, "{what}");
    }

    {
        let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
        let written = assert_done(fixture.store.hold(&intent, &[], &[debt()]));
        assert_eq!(written.open(), &intent);
        let stored = bytes_at(&fixture, &held).expect("the envelope is at its name");
        let Decoded::Record(stored) = decode_held(&stored) else {
            panic!("the envelope written is malformed");
        };
        assert_eq!(stored.open().bytes, OPEN_FILE.as_bytes());
    }

    // With both names holding a file, the order of the reads shows.
    let fixture = fixture(&[(&open, OPEN_FILE.as_bytes()), (&held, HELD_DEBT.as_bytes())]);
    let log = logged(&fixture);
    assert_done(fixture.store.hold(&intent, &[], &[debt()]));
    let looks: Vec<String> = log
        .entries()
        .into_iter()
        .filter(|(point, _)| *point == Point::Store(Stage::ReadLook))
        .map(|(_, item)| item)
        .collect();
    assert_eq!(
        looks.first(),
        Some(&open),
        "the open record is read before the envelope's name: {looks:?}"
    );

    // A record that is not open is held by nothing, though it stands beside.
    let done = done_of_open();
    let fixture = self::fixture(&[(&open, &done)]);
    let outcome = fixture.store.hold(&record_of(&done), &[], &[]);
    assert!(matches!(outcome, Outcome::NotDone(_)), "{outcome:?}");
    assert_eq!(bytes_at(&fixture, &held), None);
}

fn record_of(bytes: &[u8]) -> MoveIntent {
    match decode(bytes) {
        Decoded::Record(intent) => intent,
        Decoded::Malformed(why) => panic!("the record is malformed: {why}"),
    }
}

/// A held envelope is removed only once it holds nothing back: every path
/// released, no private name owed, and no open record of its move left,
/// whose absence is synced first. It goes only while its name holds its
/// owner's bytes.
#[test]
fn a_held_decision_goes_only_once_it_holds_nothing_back() {
    let (open, held) = (open_rel(OPEN_EXT4_ID), held_rel(OPEN_EXT4_ID));
    let release = |wire: &mut HeldWire| {
        for path in &mut wire.paths {
            path.phase = HeldPhase::Released;
        }
    };
    let released = held_with(|wire| {
        release(wire);
        wire.private_pending.clear();
    });
    let owing = held_with(release);
    let holding = held_with(|wire| wire.private_pending.clear());

    for (what, kept_back) in [("a private name owed", &owing), ("a path held", &holding)] {
        let fixture = fixture(&[(&held, &kept_back.bytes)]);
        let log = logged(&fixture);
        let outcome = fixture.store.remove_held(kept_back);
        assert!(
            matches!(outcome, Outcome::NotDone(_)),
            "{what}: {outcome:?}"
        );
        assert_eq!(
            bytes_at(&fixture, &held).as_ref(),
            Some(&kept_back.bytes),
            "{what}"
        );
        assert_eq!(log.entries(), [], "{what}: nothing is read or synced");
    }

    let fixture = fixture(&[
        (&open, OPEN_EXT4.as_bytes()),
        (&held, HELD_PATHS.as_bytes()),
    ]);
    {
        let log = logged(&fixture);
        let outcome = fixture.store.remove_held(&released);
        assert!(
            matches!(outcome, Outcome::NotDone(_)),
            "its open record is there: {outcome:?}"
        );
        assert_eq!(kept(&log, &REMOVAL), [], "nothing is removed or synced");
        assert_eq!(names(&fixture, "moves"), [format!("{OPEN_EXT4_ID}.json")]);
    }
    std::fs::remove_file(fixture.records.root().join(&open)).unwrap();
    {
        let log = logged(&fixture);
        let outcome = fixture.store.remove_held(&released);
        assert!(
            matches!(
                outcome,
                Outcome::NotDone(ChanError::WriteConflict {
                    current_mtime_ns: None
                })
            ),
            "other bytes at its name: {outcome:?}"
        );
        assert_eq!(
            bytes_at(&fixture, &held).as_deref(),
            Some(HELD_PATHS.as_bytes())
        );
        let expected = [
            stage(Stage::UnlinkDirSync, "moves"),
            stage(Stage::DropReread, &held),
        ];
        assert_eq!(kept(&log, &REMOVAL), expected);
    }
    seed(&fixture.records, &held, &released.bytes);
    let log = logged(&fixture);
    assert_done(fixture.store.remove_held(&released));
    assert_eq!(bytes_at(&fixture, &held), None);
    let expected = [
        stage(Stage::UnlinkDirSync, "moves"),
        stage(Stage::DropReread, &held),
        stage(Stage::Unlink, &held),
        stage(Stage::UnlinkDirSync, "moves-held"),
        (Point::Durable(Transition::HeldRemoved), held.clone()),
    ];
    assert_eq!(kept(&log, &REMOVAL), expected);
}

/// A creation answers by how far it came: not done while its record has no
/// name, and unknown from the call that gives the name on, whatever fails.
/// A failure before the name is given leaves nothing, not a temporary. The
/// same call again settles either: it creates what is not there and proves
/// what it finds. A record whose name holds other bytes at the end, or whose
/// directory is no longer at its name, is not done.
#[test]
fn a_creation_that_fails_answers_by_how_far_it_came() {
    let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let intent = record(OPEN_FILE);
    let record_alone = vec![format!("{OPEN_FILE_ID}.json")];

    // The stage that fails, and whether the record has its name by then.
    let cuts = [
        (Stage::NewTempSync, false),
        (Stage::NewPublish, false),
        (Stage::NewDirSync, true),
        (Stage::NewClimbSync, true),
        (Stage::NewEnd, true),
    ];
    for (cut, named) in cuts {
        let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
        let root = fixture.records.root().to_path_buf();
        {
            let _failing = move_hooks::fail_at(&root, &held, Point::Store(cut), 1);
            let outcome = fixture.store.hold(&intent, &[], &[debt()]);
            let answered = (
                matches!(outcome, Outcome::NotDone(_)),
                matches!(outcome, Outcome::Unknown(_)),
            );
            let not_done = cut == Stage::NewTempSync;
            assert_eq!(answered, (not_done, !not_done), "{cut:?}: {outcome:?}");
        }
        let left = if named { record_alone.clone() } else { vec![] };
        assert_eq!(names(&fixture, "moves-held"), left, "{cut:?}");

        let log = logged(&fixture);
        let written = assert_done(fixture.store.hold(&intent, &[], &[debt()]));
        assert_eq!(written, envelope(HELD_DEBT), "{cut:?}");
        let first = kept(&log, &[Stage::NewTempSync, Stage::ProveRead]);
        let expected = if named {
            stage(Stage::ProveRead, &held)
        } else {
            stage(Stage::NewTempSync, &held)
        };
        assert_eq!(first.first(), Some(&expected), "{cut:?}: {first:?}");
        assert_eq!(names(&fixture, "moves-held"), record_alone, "{cut:?}");
    }

    // At the end of a creation that ran whole, another program acts.
    let at_the_end = |act: fn(&std::path::Path, &str) -> io::Result<()>| {
        let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
        let _acting = move_hooks::observe({
            let (root, held) = (fixture.records.root().to_path_buf(), held.clone());
            move |reached| {
                if reached.scope == root && reached.point == Point::Store(Stage::NewEnd) {
                    act(&root, &held)?;
                }
                Ok(())
            }
        });
        fixture.store.hold(&intent, &[], &[debt()])
    };
    let outcome = at_the_end(|root, held| std::fs::write(root.join(held), b"another program's"));
    assert!(
        matches!(outcome, Outcome::Unknown(_)),
        "other bytes at the name: {outcome:?}"
    );
    // A directory another program put in the place of the record's own,
    // holding a file of the record's bytes at its name.
    #[cfg(unix)]
    {
        let outcome = at_the_end(|root, held| {
            std::fs::rename(root.join("moves-held"), root.join("aside"))?;
            std::fs::create_dir(root.join("moves-held"))?;
            std::fs::write(root.join(held), HELD_DEBT)
        });
        assert!(
            matches!(outcome, Outcome::Unknown(_)),
            "the record's directory is not at its name: {outcome:?}"
        );
    }
}

/// What the store remembers as proved is remembered of one file. Once a
/// removal may have unlinked a record, whether it ended done or failed at
/// its directory's sync, a record found at that name again, of the same
/// bytes even, is done only after a barrier of its own.
#[test]
fn a_record_found_again_at_a_removed_name_is_proved_afresh() {
    let (open, held) = (open_rel(OPEN_EXT4_ID), held_rel(OPEN_EXT4_ID));
    let intent = record(OPEN_EXT4);
    let released = held_with(|wire| {
        for path in &mut wire.paths {
            path.phase = HeldPhase::Released;
        }
        wire.private_pending.clear();
    });
    let mut stages = CREATION.to_vec();
    stages.extend(PROOF);
    let proved_afresh = [
        stage(Stage::ProveRead, &held),
        stage(Stage::ProveFileSync, &held),
        stage(Stage::ProveDirSync, "moves-held"),
        stage(Stage::ProveClimbSync, "moves-held"),
        stage(Stage::ProveEnd, &held),
        (Point::Durable(Transition::Held), held.clone()),
    ];

    for sync_fails in [false, true] {
        let fixture = fixture(&[(&open, OPEN_EXT4.as_bytes())]);
        let root = fixture.records.root().to_path_buf();
        let written = assert_done(fixture.store.hold(&intent, released.paths(), &[]));
        assert_eq!(written, released, "the store wrote it, and remembers it");
        std::fs::remove_file(root.join(&open)).unwrap();

        if sync_fails {
            let unlink_sync = Point::Store(Stage::UnlinkDirSync);
            let _failing = move_hooks::fail_at(&root, "moves-held", unlink_sync, 1);
            let outcome = fixture.store.remove_held(&released);
            assert!(matches!(outcome, Outcome::Unknown(_)), "{outcome:?}");
        } else {
            assert_done(fixture.store.remove_held(&released));
        }
        assert_eq!(bytes_at(&fixture, &held), None, "sync fails: {sync_fails}");

        // The same bytes at both names again, by no call of this store.
        seed(&fixture.records, &open, OPEN_EXT4.as_bytes());
        seed(&fixture.records, &held, &released.bytes);
        let log = logged(&fixture);
        assert_done(fixture.store.hold(&intent, released.paths(), &[]));
        assert_eq!(
            kept(&log, &stages),
            proved_afresh,
            "sync fails: {sync_fails}"
        );
    }
}

/// A held envelope goes only while no file has its open record's name, and
/// that is asked again once the name's absence is synced: a file another
/// program puts there after the read refuses the removal and keeps its
/// bytes, nothing is unlinked, and the envelope stays. The envelope stays as
/// well where the directory synced is by then not the one at its name.
#[test]
fn a_file_that_takes_the_open_name_after_its_read_holds_the_decision() {
    fn plant(root: &std::path::Path, open: &str) -> io::Result<()> {
        std::fs::create_dir_all(root.join("moves"))?;
        std::fs::write(root.join(open), b"another program's")
    }

    let (open, held) = (open_rel(OPEN_EXT4_ID), held_rel(OPEN_EXT4_ID));
    let released = held_with(|wire| {
        for path in &mut wire.paths {
            path.phase = HeldPhase::Released;
        }
        wire.private_pending.clear();
    });
    // Another program acts just before the directory `synced` is synced for
    // the open record's absence: `moves`, or the store's root, the empty
    // path, where `moves` is not there.
    type Act = fn(&std::path::Path, &str) -> io::Result<()>;
    let at_the_sync = |synced: &'static str, act: Act| {
        let fixture = fixture(&[(&held, &released.bytes)]);
        let root = fixture.records.root().to_path_buf();
        if synced == "moves" {
            std::fs::create_dir(root.join("moves")).unwrap();
        }
        let _acting = move_hooks::observe({
            let (root, open) = (root.clone(), open.clone());
            move |reached| {
                let sync = reached.point == Point::Store(Stage::UnlinkDirSync);
                if reached.scope == root && reached.item == synced && sync {
                    act(&root, &open)?;
                }
                Ok(())
            }
        });
        let log = logged(&fixture);
        let outcome = fixture.store.remove_held(&released);
        (outcome, kept(&log, &REMOVAL), fixture)
    };

    for synced in ["moves", ""] {
        let (outcome, reached, fixture) = at_the_sync(synced, plant);
        assert!(
            matches!(outcome, Outcome::NotDone(ChanError::PathAlreadyExists(_))),
            "synced {synced:?}: {outcome:?}"
        );
        assert_eq!(
            bytes_at(&fixture, &open).as_deref(),
            Some(&b"another program's"[..]),
            "synced {synced:?}"
        );
        assert_eq!(
            bytes_at(&fixture, &held).as_ref(),
            Some(&released.bytes),
            "synced {synced:?}"
        );
        let expected = [stage(Stage::UnlinkDirSync, synced)];
        assert_eq!(reached, expected, "synced {synced:?}: nothing is unlinked");
    }

    #[cfg(unix)]
    {
        let (outcome, reached, fixture) = at_the_sync("moves", |root, _| {
            std::fs::rename(root.join("moves"), root.join("aside"))?;
            std::fs::create_dir(root.join("moves"))
        });
        assert!(
            matches!(outcome, Outcome::Unknown(_)),
            "another directory at the name: {outcome:?}"
        );
        assert_eq!(bytes_at(&fixture, &held).as_ref(), Some(&released.bytes));
        assert_eq!(reached, [stage(Stage::UnlinkDirSync, "moves")]);
    }
}

// ---- the held transitions

/// The stages of a checked replacement.
const REPLACEMENT: [Stage; 6] = [
    Stage::SwapTempSync,
    Stage::SwapReread,
    Stage::SwapRename,
    Stage::SwapDirSync,
    Stage::SwapClimbSync,
    Stage::SwapEnd,
];

/// The path the golden envelope with paths holds retiring.
const RETIRING_PATH: &str = "notes/a.md";

/// The path the golden envelope with paths holds pending.
const PENDING_PATH: &str = "notes/b.excalidraw";

/// The private name the golden envelope with paths owes.
const PROBE_PATH: &str = ".chan-write-new-1f-000000000000000a";

/// The draft the pending path of the golden envelope is retired with.
fn scene_draft() -> HeldDraft {
    HeldDraft {
        name: "b (recovered).excalidraw".to_string(),
        id: format!("v1:{}", hex(&sha(b"a draft's lifetime"))),
        len: 2,
        sha256: sha(b"{}"),
    }
}

/// The envelope `bytes` spell once `change` is made to its values and its
/// digest taken afresh, which must decode.
fn changed(bytes: &[u8], change: impl FnOnce(&mut HeldWire)) -> HeldMove {
    let mut wire: HeldWire = serde_json::from_slice(bytes).unwrap();
    change(&mut wire);
    wire.sha256 = digest_of(&HeldValues(&wire)).unwrap();
    match decode_held(&encode(&wire).unwrap()) {
        Decoded::Record(held) => held,
        Decoded::Malformed(why) => panic!("the changed envelope is malformed: {why}"),
    }
}

/// The envelope `held` as another owner wrote it meanwhile: the same
/// length, so that only its bytes tell the two apart.
fn another_owners(held: &HeldMove) -> Vec<u8> {
    let other = changed(&held.bytes, |wire| {
        wire.open.created_at += 1;
        wire.open.sha256 = digest_of(&IntentValues(&wire.open)).unwrap();
    });
    assert_eq!(other.bytes.len(), held.bytes.len());
    assert_ne!(other.bytes, held.bytes);
    other.bytes
}

/// One step of a held envelope.
struct Step {
    what: &'static str,
    /// The envelope the step starts from.
    from: HeldMove,
    /// The envelope the step must write, made from the values of `from`
    /// with no call of the store.
    to: HeldMove,
    take: fn(&MoveStore, &HeldMove) -> Outcome<HeldMove>,
    durable: Transition,
}

/// The three steps of the golden envelope with paths, each from where the
/// one before it ends: its pending path retires with a draft, its other
/// path, already retiring, is released, and the private name it owes is
/// cleared.
fn steps() -> [Step; 3] {
    let start = envelope(HELD_PATHS);
    let advanced = changed(&start.bytes, |wire| {
        let draft = scene_draft();
        wire.paths[1].phase = HeldPhase::Retiring;
        wire.paths[1].draft = Some(DraftWire {
            name: draft.name,
            id: draft.id,
            len: draft.len,
            sha256: hex(&draft.sha256),
        });
    });
    let released = changed(&advanced.bytes, |wire| {
        wire.paths[0].phase = HeldPhase::Released;
    });
    let cleared = changed(&released.bytes, |wire| wire.private_pending.clear());
    [
        Step {
            what: "a pending path retires",
            from: start,
            to: advanced.clone(),
            take: |store, held| store.advance_held(held, PENDING_PATH, Some(scene_draft())),
            durable: Transition::HeldAdvanced,
        },
        Step {
            what: "a retiring path is released",
            from: advanced,
            to: released.clone(),
            take: |store, held| store.release_path(held, RETIRING_PATH),
            durable: Transition::PathReleased,
        },
        Step {
            what: "a private name is cleared",
            from: released,
            to: cleared,
            take: |store, held| store.clear_private_debt(held, PROBE_PATH),
            durable: Transition::DebtCleared,
        },
    ]
}

/// What the writes of one store reached, in sequence, with the observers
/// that record it.
struct Reaches {
    reached: Arc<Mutex<Vec<String>>>,
    _observing: Vec<Box<dyn std::any::Any>>,
}

impl Reaches {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.reached.lock().unwrap())
    }
}

/// Record, until the value drops, every stage but a strict read's own and
/// every durable step reached under the fixture's store, each as its point,
/// a space and its item; and between them, on Unix, what the durability
/// seam shows in the store's directory `dir`: each sync of a temporary in
/// it, of the directory itself and of the store's root, and each call that
/// gives a temporary the name `leaf` in it.
fn reaches(fixture: &Fixture, dir: &'static str, leaf: &str) -> Reaches {
    let root = fixture.records.root().to_path_buf();
    let reached = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut observing: Vec<Box<dyn std::any::Any>> = Vec::new();
    observing.push(Box::new(move_hooks::observe({
        let (reached, root) = (Arc::clone(&reached), root.clone());
        move |at| {
            let read = matches!(
                at.point,
                Point::Store(Stage::ReadLook | Stage::ReadOpen | Stage::ReadEnd)
            );
            let ours = matches!(at.point, Point::Store(_) | Point::Durable(_));
            if at.scope == root && ours && !read {
                let entry = format!("{:?} {}", at.point, at.item);
                reached.lock().unwrap().push(entry);
            }
            Ok(())
        }
    })));
    #[cfg(unix)]
    observing.push(Box::new({
        use crate::fs_ops::durability_hooks::{self, Node, Op};
        let (reached, leaf) = (Arc::clone(&reached), std::ffi::OsString::from(leaf));
        durability_hooks::observe(move |op| {
            let dir = root.join(dir);
            let is = |path: &std::path::Path, node: &Node| {
                durability_hooks::node(path).is_ok_and(|at| at == *node)
            };
            let temporary = |node: &Node| {
                let made = std::fs::read_dir(&dir).into_iter().flatten().flatten();
                made.map(|entry| entry.file_name())
                    .filter(|name| name.to_str().is_some_and(fs_ops::is_made_temp_name))
                    .any(|name| is(&dir.join(name), node))
            };
            let seen = match op {
                Op::SyncDir(node) if is(&root, node) => "the root synced",
                Op::SyncDir(node) if is(&dir, node) => "the directory synced",
                Op::SyncFile(node) if temporary(node) => "the temporary synced",
                Op::Publish {
                    dir: node,
                    leaf: named,
                } if is(&dir, node) && *named == leaf => "the name given",
                _ => return Ok(()),
            };
            reached.lock().unwrap().push(seen.to_string());
            Ok(())
        })
    }));
    #[cfg(not(unix))]
    let _ = (dir, leaf);
    Reaches {
        reached,
        _observing: observing,
    }
}

/// How a call answered, with nothing of what it carries.
fn answer<T>(outcome: &Outcome<T>) -> &'static str {
    match outcome {
        Outcome::Done(_) => "done",
        Outcome::NotDone(_) => "not done",
        Outcome::Unknown(_) => "unknown",
    }
}

/// Each step of a held envelope is one replacement of its file, made only
/// while the file holds the bytes its owner holds and never by way of an
/// empty name, and a write or a removal whose effect is there counts only
/// once a barrier of that same call proved it.
///
/// A step syncs its new bytes in a temporary, reads the name once more,
/// renames the temporary over it and syncs the directory and the store's
/// root, with nothing unlinked, and answers the envelope its file then
/// holds. A file another owner wrote, before the call or between the
/// temporary and the rename, refuses the step and keeps its bytes. A rename
/// that fails leaves the envelope the step started from. A write or a
/// removal that fails at its directory's sync is not done though its effect
/// shows: the same call again is not done while its barrier fails, nothing
/// that depends on it goes on meanwhile, and it is done once the barrier
/// ran whole, a removal by syncing the absence it finds. An envelope is not
/// written beside a done record. A process killed once its envelope has its
/// name leaves a restart that cannot prove the envelope with both records,
/// and the next restart finishes.
#[test]
fn held_transitions_replace_checked_and_reprove_uncertain_writes() {
    let test = move_kill_tests::test_path(
        module_path!(),
        "held_transitions_replace_checked_and_reprove_uncertain_writes",
    );
    if let Some(child) = move_kill_tests::child() {
        move_kill_tests::run_child(&child);
    }

    // A process killed once its envelope has its name, before the
    // directory that holds the name is synced.
    let cuts = [KillAt {
        scope: Scope::Store,
        point: Point::Store(Stage::NewDirSync),
        nth: 1,
    }];
    let before = move_kill_tests::spawned();
    for row in move_kill_tests::rows(cuts.len()) {
        let left = move_kill_tests::seeded();
        let killed =
            move_kill_tests::kill(&test, "hold", &cuts[row], &left.config, left.root.path());
        assert_eq!(killed.dispatch, [""; 0], "no move ran in the child");
        let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
        let at = |rel: &str| std::fs::read_to_string(left.store.join(rel)).ok();
        let both = (Some(OPEN_FILE.to_string()), Some(HELD_DEBT.to_string()));
        assert_eq!(
            (at(&open), at(&held)),
            both,
            "the kill left the envelope at its name, beside its open record"
        );

        let fails = [Fail::barrier("moves-held")];
        let found =
            move_kill_tests::restarts(&left.config, left.root.path(), &fails, |workspace, _| {
                let store = workspace.move_store().unwrap();
                let intent = record(OPEN_FILE);
                let written = answer(&store.hold(&intent, &[], &[debt()]));
                let removed = answer(&store.remove_open(&intent));
                (written, removed, at(&open), at(&held))
            });
        assert_eq!(
            found[0],
            ("unknown", "not done", both.0.clone(), both.1.clone()),
            "the first restart cannot prove the envelope: both records stay"
        );
        assert_eq!(
            found[1],
            ("done", "done", None, both.1),
            "the second restart proves the envelope, and the open record goes"
        );
    }
    assert_eq!(
        move_kill_tests::spawned() - before,
        move_kill_tests::row_count(cuts.len()),
        "one child for each row this run takes"
    );

    let steps = steps();
    let held = held_rel(OPEN_EXT4_ID);
    let leaf = format!("{OPEN_EXT4_ID}.json");
    let envelope_alone = [leaf.clone()];
    let conflict = |outcome: &Outcome<HeldMove>| {
        matches!(
            outcome,
            Outcome::NotDone(ChanError::WriteConflict {
                current_mtime_ns: None
            })
        )
    };

    // Each step is one replacement of the envelope's file: the stages, and
    // on Unix each sync and the rename, in their places between them.
    {
        let fixture = fixture(&[(&held, HELD_PATHS.as_bytes())]);
        let mut at = envelope(HELD_PATHS);
        for step in &steps {
            let reaches = reaches(&fixture, "moves-held", &leaf);
            let written = assert_done((step.take)(&fixture.store, &at));
            let mut expected = vec![
                format!("Store(SwapTempSync) {held}"),
                "the temporary synced".to_string(),
                format!("Store(SwapReread) {held}"),
                format!("Store(SwapRename) {held}"),
                "the name given".to_string(),
                format!("Store(SwapDirSync) {held}"),
                "the directory synced".to_string(),
                format!("Store(SwapClimbSync) {held}"),
                "the root synced".to_string(),
                format!("Store(SwapEnd) {held}"),
                format!("Durable({:?}) {held}", step.durable),
            ];
            if !cfg!(unix) {
                expected.retain(|entry| !entry.starts_with("the "));
            }
            assert_eq!(reaches.take(), expected, "{}", step.what);
            assert_eq!(written, step.to, "{}", step.what);
            assert_eq!(
                bytes_at(&fixture, &held).as_ref(),
                Some(&written.bytes),
                "{}: the answer is the envelope as written",
                step.what
            );
            assert_eq!(
                names(&fixture, "moves-held"),
                envelope_alone,
                "{}",
                step.what
            );
            at = written;
        }
    }

    // Another owner's write of the envelope refuses the step and stays.
    for step in &steps {
        let foreign = another_owners(&step.from);

        // Written between the step's temporary and its rename.
        let fixture = fixture(&[(&held, &step.from.bytes)]);
        {
            let _rewriting = move_hooks::observe({
                let (root, held) = (fixture.records.root().to_path_buf(), held.clone());
                let foreign = foreign.clone();
                move |reached| {
                    let reread = reached.point == Point::Store(Stage::SwapReread);
                    if reached.scope == root && reached.item == held && reread {
                        std::fs::write(root.join(&held), &foreign)?;
                    }
                    Ok(())
                }
            });
            let log = logged(&fixture);
            let outcome = (step.take)(&fixture.store, &step.from);
            assert!(conflict(&outcome), "{}: {outcome:?}", step.what);
            let expected = [
                stage(Stage::SwapTempSync, &held),
                stage(Stage::SwapReread, &held),
            ];
            assert_eq!(
                kept(&log, &REPLACEMENT),
                expected,
                "{}: nothing is renamed",
                step.what
            );
        }
        assert_eq!(
            bytes_at(&fixture, &held).as_ref(),
            Some(&foreign),
            "{}",
            step.what
        );
        assert_eq!(
            names(&fixture, "moves-held"),
            envelope_alone,
            "{}: the temporary is removed",
            step.what
        );

        // Written before the call, and a name that holds nothing.
        for (found, there) in [("another owner's write", true), ("nothing", false)] {
            let fixture = if there {
                self::fixture(&[(&held, &foreign)])
            } else {
                self::fixture(&[])
            };
            let log = logged(&fixture);
            let outcome = (step.take)(&fixture.store, &step.from);
            assert!(conflict(&outcome), "{}, {found}: {outcome:?}", step.what);
            assert_eq!(
                kept(&log, &REPLACEMENT),
                [],
                "{}, {found}: nothing is staged",
                step.what
            );
            assert_eq!(
                bytes_at(&fixture, &held),
                there.then(|| foreign.clone()),
                "{}, {found}",
                step.what
            );
        }
    }

    // A rename that fails leaves the envelope the step started from, and
    // the same call again replaces it.
    for step in &steps {
        let fixture = fixture(&[(&held, &step.from.bytes)]);
        let root = fixture.records.root().to_path_buf();
        {
            let _failing = move_hooks::fail_at(&root, &held, Point::Store(Stage::SwapRename), 1);
            let outcome = (step.take)(&fixture.store, &step.from);
            assert!(
                matches!(outcome, Outcome::Unknown(_)),
                "{}: {outcome:?}",
                step.what
            );
        }
        assert_eq!(
            bytes_at(&fixture, &held).as_ref(),
            Some(&step.from.bytes),
            "{}: the name holds what it held",
            step.what
        );
        assert_eq!(
            names(&fixture, "moves-held"),
            envelope_alone,
            "{}",
            step.what
        );
        let written = assert_done((step.take)(&fixture.store, &step.from));
        assert_eq!(written, step.to, "{}", step.what);
        assert_eq!(
            bytes_at(&fixture, &held).as_ref(),
            Some(&step.to.bytes),
            "{}",
            step.what
        );
    }

    let mut proving = CREATION.to_vec();
    proving.extend(REPLACEMENT);
    proving.extend(PROOF);

    // A creation that fails at its directory's sync.
    {
        let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
        let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
        let root = fixture.records.root().to_path_buf();
        let intent = record(OPEN_FILE);
        {
            let _failing = move_hooks::fail_at(&root, &held, Point::Store(Stage::NewDirSync), 1);
            let outcome = fixture.store.hold(&intent, &[], &[debt()]);
            assert!(matches!(outcome, Outcome::Unknown(_)), "{outcome:?}");
            assert_eq!(
                bytes_at(&fixture, &held).as_deref(),
                Some(HELD_DEBT.as_bytes()),
                "the envelope is readable"
            );
        }
        {
            let barrier = Point::Store(Stage::ProveDirSync);
            let _failing = move_hooks::fail_at(&root, "moves-held", barrier, 1);
            let outcome = fixture.store.hold(&intent, &[], &[debt()]);
            assert!(
                matches!(outcome, Outcome::Unknown(_)),
                "its barrier still failing: {outcome:?}"
            );
            let outcome = fixture.store.remove_open(&intent);
            assert!(
                matches!(outcome, Outcome::NotDone(_)),
                "an envelope that nothing proved: {outcome:?}"
            );
            assert_eq!(
                bytes_at(&fixture, &open).as_deref(),
                Some(OPEN_FILE.as_bytes())
            );
        }
        let log = logged(&fixture);
        let written = assert_done(fixture.store.hold(&intent, &[], &[debt()]));
        assert_eq!(written, envelope(HELD_DEBT));
        let expected = [
            stage(Stage::ProveRead, &held),
            stage(Stage::ProveFileSync, &held),
            stage(Stage::ProveDirSync, "moves-held"),
            stage(Stage::ProveClimbSync, "moves-held"),
            stage(Stage::ProveEnd, &held),
            (Point::Durable(Transition::DebtRecorded), held.clone()),
        ];
        assert_eq!(kept(&log, &proving), expected);
        assert_done(fixture.store.remove_open(&intent));
        assert_eq!(bytes_at(&fixture, &open), None);
    }

    // A replacement that fails at its directory's sync. The envelope it
    // started from was proved, so that the open record could have gone.
    {
        let open = open_rel(OPEN_EXT4_ID);
        let fixture = fixture(&[
            (&open, OPEN_EXT4.as_bytes()),
            (&held, HELD_PATHS.as_bytes()),
        ]);
        let root = fixture.records.root().to_path_buf();
        let intent = record(OPEN_EXT4);
        let step = &steps[0];
        let found = fixture.store.open_intents().unwrap();
        assert_eq!(found.held, [envelope(HELD_PATHS)], "the envelope is proved");
        let kept_back = |when: &str| {
            let outcome = fixture.store.remove_open(&intent);
            assert!(
                matches!(outcome, Outcome::NotDone(_)),
                "{when}, an envelope that nothing proved: {outcome:?}"
            );
            assert_eq!(
                bytes_at(&fixture, &open).as_deref(),
                Some(OPEN_EXT4.as_bytes()),
                "{when}"
            );
        };
        {
            let _failing = move_hooks::fail_at(&root, &held, Point::Store(Stage::SwapDirSync), 1);
            let outcome = (step.take)(&fixture.store, &step.from);
            assert!(matches!(outcome, Outcome::Unknown(_)), "{outcome:?}");
            assert_eq!(
                bytes_at(&fixture, &held).as_ref(),
                Some(&step.to.bytes),
                "the new envelope is readable"
            );
            kept_back("the directory's sync failed");
        }
        {
            let barrier = Point::Store(Stage::ProveDirSync);
            let _failing = move_hooks::fail_at(&root, "moves-held", barrier, 1);
            let log = logged(&fixture);
            let outcome = (step.take)(&fixture.store, &step.from);
            assert!(
                matches!(outcome, Outcome::Unknown(_)),
                "its barrier still failing: {outcome:?}"
            );
            assert_eq!(kept(&log, &REPLACEMENT), [], "nothing is written again");
            kept_back("the barrier failed");
        }
        let log = logged(&fixture);
        let written = assert_done((step.take)(&fixture.store, &step.from));
        assert_eq!(written, step.to);
        let expected = [
            stage(Stage::ProveRead, &held),
            stage(Stage::ProveFileSync, &held),
            stage(Stage::ProveDirSync, "moves-held"),
            stage(Stage::ProveClimbSync, "moves-held"),
            stage(Stage::ProveEnd, &held),
            (Point::Durable(step.durable), held.clone()),
        ];
        assert_eq!(kept(&log, &proving), expected);
        assert_done(fixture.store.remove_open(&intent));
        assert_eq!(bytes_at(&fixture, &open), None);
    }

    // A removal that fails at its directory's sync: its barrier is the sync
    // of the absence it finds, and no step is named durable before it ran.
    {
        let open = open_rel(OPEN_FILE_ID);
        let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
        let root = fixture.records.root().to_path_buf();
        let intent = record(OPEN_FILE);
        let unlinked = vec![
            stage(Stage::DropReread, &open),
            stage(Stage::Unlink, &open),
            stage(Stage::UnlinkDirSync, "moves"),
        ];
        let found_absent = vec![
            stage(Stage::DropReread, &open),
            stage(Stage::UnlinkDirSync, "moves"),
        ];
        for (when, expected) in [
            ("the unlink issued", &unlinked),
            ("the name already absent", &found_absent),
        ] {
            let sync = Point::Store(Stage::UnlinkDirSync);
            let _failing = move_hooks::fail_at(&root, "moves", sync, 1);
            let log = logged(&fixture);
            let outcome = fixture.store.remove_open(&intent);
            assert!(
                matches!(outcome, Outcome::Unknown(_)),
                "{when}: {outcome:?}"
            );
            assert_eq!(bytes_at(&fixture, &open), None, "{when}");
            assert_eq!(&kept(&log, &REMOVAL), expected, "{when}");
        }
        let log = logged(&fixture);
        assert_done(fixture.store.remove_open(&intent));
        let mut expected = found_absent;
        expected.push((Point::Durable(Transition::OpenRemoved), open.clone()));
        assert_eq!(
            kept(&log, &REMOVAL),
            expected,
            "the absence is synced, and nothing is unlinked"
        );
    }

    // No envelope is written beside a done record, which stays.
    {
        let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
        let done = done_of_open();
        let fixture = fixture(&[(&open, &done)]);
        let log = logged(&fixture);
        let outcome = fixture.store.hold(&record(OPEN_FILE), &[], &[debt()]);
        assert!(matches!(outcome, Outcome::NotDone(_)), "{outcome:?}");
        assert_eq!(bytes_at(&fixture, &open), Some(done));
        assert_eq!(bytes_at(&fixture, &held), None);
        assert_eq!(kept(&log, &CREATION), [], "nothing is written");
    }
}

/// A replacement answers by how far it came: not done while the name holds
/// what it held, and unknown from the rename on, whatever fails. A failure
/// leaves no temporary. The same call again settles either: it replaces
/// what is not replaced and proves what it finds. A record whose name holds
/// other bytes at the end, or whose directory is no longer at its name, is
/// not done. Only a regular file that holds exactly the bytes given is
/// replaced, in a directory that is there, by a record within the store's
/// bound.
#[test]
fn a_replacement_that_fails_answers_by_how_far_it_came() {
    let held = held_rel(OPEN_EXT4_ID);
    let envelope_alone = [format!("{OPEN_EXT4_ID}.json")];
    let steps = steps();
    let step = &steps[0];

    // The stage that fails, whether the rename is issued before it, and
    // whether the name holds the new record by then.
    let cuts = [
        (Stage::SwapTempSync, false, false),
        (Stage::SwapReread, false, false),
        (Stage::SwapRename, true, false),
        (Stage::SwapDirSync, true, true),
        (Stage::SwapClimbSync, true, true),
        (Stage::SwapEnd, true, true),
    ];
    for (cut, issued, replaced) in cuts {
        let fixture = fixture(&[(&held, &step.from.bytes)]);
        let root = fixture.records.root().to_path_buf();
        {
            let _failing = move_hooks::fail_at(&root, &held, Point::Store(cut), 1);
            let outcome = (step.take)(&fixture.store, &step.from);
            let expected = if issued { "unknown" } else { "not done" };
            assert_eq!(answer(&outcome), expected, "{cut:?}: {outcome:?}");
        }
        let left = if replaced { &step.to } else { &step.from };
        assert_eq!(
            bytes_at(&fixture, &held).as_ref(),
            Some(&left.bytes),
            "{cut:?}"
        );
        assert_eq!(
            names(&fixture, "moves-held"),
            envelope_alone,
            "{cut:?}: no temporary is left"
        );

        let log = logged(&fixture);
        let written = assert_done((step.take)(&fixture.store, &step.from));
        assert_eq!(written, step.to, "{cut:?}");
        let first = kept(&log, &[Stage::SwapTempSync, Stage::ProveRead]);
        let expected = if replaced {
            stage(Stage::ProveRead, &held)
        } else {
            stage(Stage::SwapTempSync, &held)
        };
        assert_eq!(first.first(), Some(&expected), "{cut:?}: {first:?}");
        assert_eq!(
            bytes_at(&fixture, &held).as_ref(),
            Some(&step.to.bytes),
            "{cut:?}"
        );
        assert_eq!(names(&fixture, "moves-held"), envelope_alone, "{cut:?}");
    }

    // At the end of a replacement that ran whole, another program acts.
    type Act = Box<dyn Fn(&std::path::Path, &str) -> io::Result<()> + Send + Sync>;
    let at_the_end = |act: Act| {
        let fixture = fixture(&[(&held, &step.from.bytes)]);
        let _acting = move_hooks::observe({
            let (root, held) = (fixture.records.root().to_path_buf(), held.clone());
            move |reached| {
                if reached.scope == root && reached.point == Point::Store(Stage::SwapEnd) {
                    act(&root, &held)?;
                }
                Ok(())
            }
        });
        (step.take)(&fixture.store, &step.from)
    };
    let outcome = at_the_end(Box::new(|root, held| {
        std::fs::write(root.join(held), b"another program's")
    }));
    assert!(
        matches!(outcome, Outcome::Unknown(_)),
        "other bytes at the name: {outcome:?}"
    );
    // A directory another program put in the place of the record's own,
    // holding a file of the new record's bytes at its name.
    #[cfg(unix)]
    {
        let replaced = step.to.bytes.clone();
        let outcome = at_the_end(Box::new(move |root, held| {
            std::fs::rename(root.join("moves-held"), root.join("aside"))?;
            std::fs::create_dir(root.join("moves-held"))?;
            std::fs::write(root.join(held), &replaced)
        }));
        assert!(
            matches!(outcome, Outcome::Unknown(_)),
            "the record's directory is not at its name: {outcome:?}"
        );
    }

    // The replacement itself, with no read ahead of it.
    let nowhere = fixture(&[]);
    let outcome = nowhere.records.replace_checked(&held, b"prior", b"next");
    assert!(
        matches!(outcome, Outcome::NotDone(ChanError::NotFound(_))),
        "a directory that is not there: {outcome:?}"
    );
    assert_eq!(
        std::fs::read_dir(nowhere.records.root()).unwrap().count(),
        0,
        "no directory is made"
    );

    let fixture = fixture(&[
        (&held, b"prior"),
        ("moves-held/longer.json", b"prior and more"),
        ("moves-held/shorter.json", b"pri"),
    ]);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&held, fixture.records.root().join("moves-held/link.json")).unwrap();
    let before = names(&fixture, "moves-held");
    let refused: &[(&str, bool)] = &[
        ("moves-held/longer.json", true),
        ("moves-held/shorter.json", true),
        ("moves-held/absent.json", true),
        #[cfg(unix)]
        ("moves-held/link.json", false),
    ];
    for (rel, conflict) in refused {
        let log = logged(&fixture);
        let outcome = fixture.records.replace_checked(rel, b"prior", b"next");
        let answered = (
            matches!(
                outcome,
                Outcome::NotDone(ChanError::WriteConflict {
                    current_mtime_ns: None
                })
            ),
            matches!(outcome, Outcome::NotDone(ChanError::SpecialFile { .. })),
        );
        assert_eq!(answered, (*conflict, !*conflict), "{rel}: {outcome:?}");
        let expected = [
            stage(Stage::SwapTempSync, rel),
            stage(Stage::SwapReread, rel),
        ];
        assert_eq!(kept(&log, &REPLACEMENT), expected, "{rel}: no rename");
        assert_eq!(names(&fixture, "moves-held"), before, "{rel}");
    }
    assert_eq!(
        bytes_at(&fixture, "moves-held/longer.json").as_deref(),
        Some(&b"prior and more"[..])
    );
    assert_eq!(
        bytes_at(&fixture, "moves-held/shorter.json").as_deref(),
        Some(&b"pri"[..])
    );
    assert_eq!(bytes_at(&fixture, &held).as_deref(), Some(&b"prior"[..]));

    let over = vec![b'x'; usize::try_from(RECOVERY_RECORD_LIMIT).unwrap() + 1];
    let log = logged(&fixture);
    let outcome = fixture.records.replace_checked(&held, b"prior", &over);
    assert!(
        matches!(outcome, Outcome::NotDone(ChanError::WriteTooLarge { .. })),
        "a record over the bound: {outcome:?}"
    );
    assert_eq!(kept(&log, &REPLACEMENT), [], "nothing is staged");
    assert_eq!(names(&fixture, "moves-held"), before);
    assert_eq!(bytes_at(&fixture, &held).as_deref(), Some(&b"prior"[..]));

    let log = logged(&fixture);
    assert_done(fixture.records.replace_checked(&held, b"prior", b"next"));
    assert_eq!(bytes_at(&fixture, &held).as_deref(), Some(&b"next"[..]));
    let expected: Vec<_> = REPLACEMENT.iter().map(|at| stage(*at, &held)).collect();
    assert_eq!(kept(&log, &REPLACEMENT), expected);
    assert_eq!(names(&fixture, "moves-held"), before);
}

/// A held envelope takes only the step it is at: a path retires only from
/// pending and is released only from retiring, and only a private name the
/// envelope owes is cleared. Any other step is refused before the store is
/// read, and the envelope's file stays as it is. A path with no unsaved
/// text retires with no draft, a step taken is not taken again from its
/// own answer, and of two private names owed only the one named is cleared.
/// An envelope that lists a path or a private name twice, or records a
/// draft for a pending path, is not written at all.
#[test]
fn a_held_envelope_takes_only_the_step_it_is_at() {
    type Take = fn(&MoveStore, &HeldMove) -> Outcome<HeldMove>;
    let held = held_rel(OPEN_EXT4_ID);
    let start = envelope(HELD_PATHS);
    let released = changed(&start.bytes, |wire| {
        wire.paths[0].phase = HeldPhase::Released;
    });
    let refused: [(&str, &HeldMove, Take); 7] = [
        ("retiring a path that is retiring", &start, |store, held| {
            store.advance_held(held, RETIRING_PATH, None)
        }),
        (
            "retiring a path that is released",
            &released,
            |store, held| store.advance_held(held, RETIRING_PATH, None),
        ),
        ("retiring a path that is not held", &start, |store, held| {
            store.advance_held(held, "notes/c.md", None)
        }),
        ("releasing a path that is pending", &start, |store, held| {
            store.release_path(held, PENDING_PATH)
        }),
        (
            "releasing a path that is released",
            &released,
            |store, held| store.release_path(held, RETIRING_PATH),
        ),
        (
            "releasing a path that is not held",
            &start,
            |store, held| store.release_path(held, "notes/c.md"),
        ),
        (
            "clearing a private name that is not owed",
            &start,
            |store, held| store.clear_private_debt(held, DEBT_PATH),
        ),
    ];
    for (what, from, take) in refused {
        let fixture = fixture(&[(&held, &from.bytes)]);
        let log = logged(&fixture);
        let outcome = take(&fixture.store, from);
        assert!(
            matches!(outcome, Outcome::NotDone(_)),
            "{what}: {outcome:?}"
        );
        assert_eq!(log.entries(), [], "{what}: nothing is read or written");
        assert_eq!(
            bytes_at(&fixture, &held).as_ref(),
            Some(&from.bytes),
            "{what}"
        );
    }

    let fixture = fixture(&[(&held, HELD_PATHS.as_bytes())]);
    let written = assert_done(fixture.store.advance_held(&start, PENDING_PATH, None));
    let expected = changed(&start.bytes, |wire| {
        wire.paths[1].phase = HeldPhase::Retiring;
    });
    assert_eq!(written, expected, "a path with no unsaved text");
    let outcome = fixture.store.advance_held(&written, PENDING_PATH, None);
    assert!(
        matches!(outcome, Outcome::NotDone(_)),
        "a step taken, from its own answer: {outcome:?}"
    );
    assert_eq!(
        bytes_at(&fixture, &held).as_ref(),
        Some(&written.bytes),
        "the envelope stays as the step wrote it"
    );

    // An envelope that breaks a rule of its record is not written: a
    // pending path that records a draft, a path listed twice, a private
    // name owed twice. Its open record stands beside it, so nothing else
    // refuses it.
    let open = open_rel(OPEN_EXT4_ID);
    let pending_with_draft = {
        let mut paths = start.paths().to_vec();
        paths[1].draft = Some(scene_draft());
        (paths, start.debts().to_vec())
    };
    let path_twice = {
        let mut paths = start.paths().to_vec();
        let mut again = paths[1].clone();
        again.new_path = "archive/c.excalidraw".to_string();
        paths.push(again);
        (paths, start.debts().to_vec())
    };
    let debt_twice = {
        let mut debts = start.debts().to_vec();
        let again = PrivateDebt::unproved(PROBE_PATH.to_string(), PrivateRole::ProbeLeaf);
        debts.push(again);
        (start.paths().to_vec(), debts)
    };
    for (why, (paths, debts)) in [
        ("a pending path records a draft", pending_with_draft),
        ("a path is held twice", path_twice),
        ("a private name is owed twice", debt_twice),
    ] {
        let fixture = self::fixture(&[(&open, OPEN_EXT4.as_bytes())]);
        let log = logged(&fixture);
        let outcome = fixture.store.hold(start.open(), &paths, &debts);
        assert!(
            matches!(&outcome, Outcome::NotDone(ChanError::Io(said)) if said.ends_with(why)),
            "{why}: {outcome:?}"
        );
        assert_eq!(kept(&log, &CREATION), [], "{why}: nothing is written");
        assert_eq!(names(&fixture, "moves-held"), [""; 0], "{why}");
        assert_eq!(
            bytes_at(&fixture, &open).as_deref(),
            Some(OPEN_EXT4.as_bytes()),
            "{why}"
        );
    }

    // Of two private names owed, the one named is cleared. The second is
    // the private name the folder's open record seals beside its source.
    let private = ".chan-write-new-1f-0000000000000009";
    let owing_two = changed(&start.bytes, |wire| {
        wire.private_pending.push(DebtWire {
            path: private.to_string(),
            role: PrivateRole::PrivateLeaf,
            witness: None,
        });
    });
    for (cleared, kept_owed) in [(private, 0), (PROBE_PATH, 1)] {
        let fixture = self::fixture(&[(&held, &owing_two.bytes)]);
        let written = assert_done(fixture.store.clear_private_debt(&owing_two, cleared));
        let expected = changed(&owing_two.bytes, |wire| {
            let kept_owed = wire.private_pending.swap_remove(kept_owed);
            wire.private_pending = vec![kept_owed];
        });
        assert_eq!(written, expected, "clearing {cleared}");
    }
}

/// What the store remembers as proved at a name is remembered of the file
/// there. A replacement that ran whole leaves its new bytes remembered: the
/// same step again pays no barrier and writes nothing, and the open record
/// beside the envelope may go at once. A replacement that may have renamed
/// leaves nothing remembered of the bytes it replaced: found at the name
/// again, they are done only after a barrier of their own.
#[test]
fn what_is_proved_at_a_name_does_not_outlive_its_replacement() {
    let (open, held) = (open_rel(OPEN_EXT4_ID), held_rel(OPEN_EXT4_ID));
    let intent = record(OPEN_EXT4);
    let steps = steps();
    let step = &steps[0];
    let mut stages = CREATION.to_vec();
    stages.extend(REPLACEMENT);
    stages.extend(PROOF);

    {
        let fixture = fixture(&[
            (&open, OPEN_EXT4.as_bytes()),
            (&held, HELD_PATHS.as_bytes()),
        ]);
        let written = assert_done((step.take)(&fixture.store, &step.from));
        let log = logged(&fixture);
        let again = assert_done((step.take)(&fixture.store, &step.from));
        assert_eq!(again, written);
        let expected = [(Point::Durable(step.durable), held.clone())];
        assert_eq!(kept(&log, &stages), expected, "replaced by this store");
        assert_done(fixture.store.remove_open(&intent));
        assert_eq!(bytes_at(&fixture, &open), None);
    }

    let fixture = fixture(&[(&open, OPEN_EXT4.as_bytes())]);
    let root = fixture.records.root().to_path_buf();
    let start = assert_done(
        fixture
            .store
            .hold(&intent, step.from.paths(), step.from.debts()),
    );
    assert_eq!(start, step.from, "the store wrote it, and remembers it");
    {
        let _failing = move_hooks::fail_at(&root, &held, Point::Store(Stage::SwapDirSync), 1);
        let outcome = (step.take)(&fixture.store, &start);
        assert!(matches!(outcome, Outcome::Unknown(_)), "{outcome:?}");
    }
    assert_eq!(bytes_at(&fixture, &held).as_ref(), Some(&step.to.bytes));

    // The bytes that were replaced, at the name again by no call of this
    // store.
    seed(&fixture.records, &held, &start.bytes);
    let log = logged(&fixture);
    assert_done(fixture.store.hold(&intent, start.paths(), start.debts()));
    let proved_afresh = [
        stage(Stage::ProveRead, &held),
        stage(Stage::ProveFileSync, &held),
        stage(Stage::ProveDirSync, "moves-held"),
        stage(Stage::ProveClimbSync, "moves-held"),
        stage(Stage::ProveEnd, &held),
        (Point::Durable(Transition::Held), held.clone()),
    ];
    assert_eq!(kept(&log, &stages), proved_afresh);
}

/// An open record goes past a held envelope only where that envelope holds
/// the record's very bytes. An envelope written and proved beside one
/// revision of the record does not free another revision that has the name
/// since: the removal is refused with nothing removed, and the name keeps
/// the revision it holds. A done record is not removed as an open one: it
/// is refused before anything is read.
#[test]
fn an_open_goes_only_past_a_decision_that_embeds_its_very_bytes() {
    let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let first = record(OPEN_FILE);
    let second = record_of(&amended_open());
    assert_eq!(
        (first.intent_id(), first.is_done(), second.is_done()),
        (second.intent_id(), false, false),
        "two open revisions of one move's record"
    );

    let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
    let written = assert_done(fixture.store.hold(&first, &[], &[debt()]));
    assert_eq!(written.open(), &first, "the envelope embeds the first");
    assert_eq!(bytes_at(&fixture, &held).as_ref(), Some(&written.bytes));
    seed(&fixture.records, &open, &second.bytes);
    let log = logged(&fixture);
    let past_another = fixture.store.remove_open(&second);

    let done = done_of_open();
    let finished = self::fixture(&[(&open, &done)]);
    let finished_log = logged(&finished);
    let as_open = finished.store.remove_open(&record_of(&done));

    assert_eq!(
        (answer(&past_another), answer(&as_open)),
        ("not done", "not done"),
        "(past an envelope that embeds another revision, a done record): {past_another:?}, \
         {as_open:?}"
    );
    assert_eq!(
        bytes_at(&fixture, &open).as_ref(),
        Some(&second.bytes),
        "the revision at the name stays"
    );
    assert_eq!(kept(&log, &REMOVAL), [], "nothing is removed or synced");
    assert_eq!(
        bytes_at(&finished, &open),
        Some(done),
        "the done record stays"
    );
    assert_eq!(finished_log.entries(), [], "nothing is read or removed");
}

/// A checked removal removes the file it compared and no other. It never
/// unlinks at a name it read as holding nothing: a record put at the name
/// once that read is made, before the directory is synced for the absence,
/// stays with its bytes, and the removal is not done over it, where the
/// name's directory is there and where it is made along with the record. An
/// entry that is no regular file is refused and left. And the removal's
/// end is checked: where another directory has the name of the record's
/// own by the time the record is unlinked, the removal is not done, and a
/// file of the record's bytes in the new directory stays. That last arm
/// shows the end check alone. Nothing here shows that the unlink is made
/// in the directory the comparison was made in: no stage lies between the
/// comparison and the removal's own look at the name.
#[test]
fn a_checked_removal_removes_only_the_file_it_compared() {
    let open = open_rel(OPEN_FILE_ID);
    // The record arrives just before the directory `synced` is synced for
    // the name's absence: `moves`, or the store's root, the empty path,
    // where `moves` is not there.
    let arrives = |synced: &'static str| {
        let fixture = fixture(&[]);
        let root = fixture.records.root().to_path_buf();
        if synced == "moves" {
            std::fs::create_dir(root.join("moves")).unwrap();
        }
        let _arriving = move_hooks::observe({
            let (root, open) = (root.clone(), open.clone());
            move |reached| {
                let sync = reached.point == Point::Store(Stage::UnlinkDirSync);
                if reached.scope == root && reached.item == synced && sync {
                    std::fs::create_dir_all(root.join("moves"))?;
                    std::fs::write(root.join(&open), OPEN_FILE)?;
                }
                Ok(())
            }
        });
        let log = logged(&fixture);
        let outcome = fixture.records.remove_checked(&open, OPEN_FILE.as_bytes());
        (outcome, kept(&log, &REMOVAL), fixture)
    };
    let beside = arrives("moves");
    let alone = arrives("");
    assert_eq!(
        (answer(&beside.0), answer(&alone.0)),
        ("not done", "not done"),
        "(its directory there, its directory made with it): {:?}, {:?}",
        beside.0,
        alone.0
    );
    for (synced, (outcome, reached, fixture)) in [("moves", beside), ("", alone)] {
        assert!(
            matches!(outcome, Outcome::NotDone(ChanError::PathAlreadyExists(_))),
            "synced {synced:?}: {outcome:?}"
        );
        assert_eq!(
            bytes_at(&fixture, &open).as_deref(),
            Some(OPEN_FILE.as_bytes()),
            "synced {synced:?}: the record that arrived stays"
        );
        let expected = [
            stage(Stage::DropReread, &open),
            stage(Stage::UnlinkDirSync, synced),
        ];
        assert_eq!(reached, expected, "synced {synced:?}: nothing is unlinked");
    }

    let fixture = fixture(&[]);
    let at_the_name = fixture.records.root().join(&open);
    std::fs::create_dir_all(&at_the_name).unwrap();
    let outcome = fixture.records.remove_checked(&open, OPEN_FILE.as_bytes());
    assert!(
        matches!(
            outcome,
            Outcome::NotDone(ChanError::WriteConflict {
                current_mtime_ns: None
            })
        ),
        "a directory at the name: {outcome:?}"
    );
    assert!(at_the_name.is_dir(), "the directory stays");

    // As the removal reaches its unlink, having looked at the name in the
    // directory it holds, another program puts a directory in the place of
    // the record's own, holding a file of the record's bytes at its name.
    // What answers is the removal's end check: a removal that walked to the
    // directory again before its unlink would answer the same here.
    #[cfg(unix)]
    {
        let fixture = self::fixture(&[(&open, OPEN_FILE.as_bytes())]);
        let _replacing = move_hooks::observe({
            let (root, open) = (fixture.records.root().to_path_buf(), open.clone());
            move |reached| {
                let unlink = reached.point == Point::Store(Stage::Unlink);
                if reached.scope == root && reached.item == open && unlink {
                    std::fs::rename(root.join("moves"), root.join("aside"))?;
                    std::fs::create_dir(root.join("moves"))?;
                    std::fs::write(root.join(&open), OPEN_FILE)?;
                }
                Ok(())
            }
        });
        let outcome = fixture.records.remove_checked(&open, OPEN_FILE.as_bytes());
        assert!(
            matches!(outcome, Outcome::Unknown(_)),
            "the record's directory is not at its name: {outcome:?}"
        );
        assert_eq!(
            bytes_at(&fixture, &open).as_deref(),
            Some(OPEN_FILE.as_bytes()),
            "the file that was not compared stays"
        );
        assert_eq!(
            names(&fixture, "aside"),
            [""; 0],
            "the record compared is the one unlinked"
        );
    }
}

/// One call at a time changes the records of a move. A step started from an
/// envelope while another step from that same envelope stands between its
/// check of the envelope's bytes and its rename is refused with nothing
/// staged. The step in flight is done, and its envelope is what the name
/// holds. The refused step, tried again from the envelope it still holds,
/// meets other bytes at the name.
#[test]
fn a_step_started_while_another_of_its_move_is_in_flight_is_refused() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let held = held_rel(OPEN_EXT4_ID);
    let steps = steps();
    let (start, advanced) = (&steps[0].from, &steps[0].to);
    let phase = |path: &str| {
        let at = start.paths().iter().find(|held| held.path == path);
        at.map(|held| held.phase)
    };
    assert_eq!(
        (phase(PENDING_PATH), phase(RETIRING_PATH)),
        (Some(HeldPhase::Pending), Some(HeldPhase::Retiring)),
        "either step may start from the one envelope"
    );
    let conflict = |outcome: &Outcome<HeldMove>| {
        matches!(
            outcome,
            Outcome::NotDone(ChanError::WriteConflict {
                current_mtime_ns: None
            })
        )
    };

    let fixture = fixture(&[(&held, &start.bytes)]);
    let store = Arc::new(MoveStore::open(Arc::clone(&fixture.records)));
    let second = Arc::new(Mutex::new(None));
    let _stepping = move_hooks::observe({
        let (root, held) = (fixture.records.root().to_path_buf(), held.clone());
        let (store, start, second) = (Arc::clone(&store), start.clone(), Arc::clone(&second));
        let once = AtomicBool::new(true);
        move |reached| {
            let rename = reached.point == Point::Store(Stage::SwapRename);
            let ours = reached.scope == root && reached.item == held && rename;
            if ours && once.swap(false, Ordering::SeqCst) {
                let outcome = store.release_path(&start, RETIRING_PATH);
                *second.lock().unwrap() = Some(outcome);
            }
            Ok(())
        }
    });
    let log = logged(&fixture);
    let first = (steps[0].take)(&store, start);
    let second = second.lock().unwrap().take();
    assert_eq!(
        (second.as_ref().map(answer), answer(&first)),
        (Some("not done"), "done"),
        "(the step started at the other's rename, the step in flight)"
    );
    assert!(second.as_ref().is_some_and(conflict), "{second:?}");
    assert_eq!(&assert_done(first), advanced);
    assert_eq!(
        bytes_at(&fixture, &held).as_ref(),
        Some(&advanced.bytes),
        "the name holds the envelope of the step in flight"
    );
    let expected = [
        stage(Stage::SwapTempSync, &held),
        (Point::Durable(Transition::HeldAdvanced), held.clone()),
    ];
    assert_eq!(
        kept(&log, &[Stage::SwapTempSync]),
        expected,
        "the refused step staged nothing"
    );
    assert_eq!(
        names(&fixture, "moves-held"),
        [format!("{OPEN_EXT4_ID}.json")]
    );

    let again = store.release_path(start, RETIRING_PATH);
    assert!(
        conflict(&again),
        "from the envelope it still holds: {again:?}"
    );
    assert_eq!(bytes_at(&fixture, &held).as_ref(), Some(&advanced.bytes));
}

/// A barrier proves the bytes it read. A record written in place once the
/// barrier has read it, with the same length and its modification time put
/// back, so that it is the same file and only its change time moved, is not
/// proved: the barrier's end finds the file changed since it was read. The
/// bytes that write left are proved by a barrier of their own.
#[test]
fn a_record_written_in_place_during_its_barrier_is_not_proved() {
    use std::io::Write as _;
    use std::time::{Duration, Instant};

    let done = open_rel(DONE_ID);
    let edited = DONE.to_ascii_uppercase();
    assert_eq!(edited.len(), DONE.len());
    assert_ne!(edited, DONE);
    let fixture = fixture(&[(&done, DONE.as_bytes())]);

    // Whether the write moved the record's change time, once it is made:
    // a clock coarser than the time since the record was written can stamp
    // a write with the change time the file had, so the same write is made
    // again until the change time moves, for at most 2 s.
    let moved = Arc::new(Mutex::new(None));
    let _writing = move_hooks::observe({
        let (root, done) = (fixture.records.root().to_path_buf(), done.clone());
        let (edited, moved) = (edited.clone(), Arc::clone(&moved));
        move |reached| {
            let end = reached.point == Point::Store(Stage::ProveEnd);
            let ours = reached.scope == root && reached.item == done && end;
            if !ours || moved.lock().unwrap().is_some() {
                return Ok(());
            }
            let path = root.join(&done);
            let (folder, leaf) = (path.parent().unwrap(), path.file_name().unwrap());
            let folder = cap_std::fs::Dir::open_ambient_dir(folder, cap_std::ambient_authority())?;
            let changed = || {
                let look = crate::file_identity::file_at(&folder, leaf)?;
                Ok::<_, io::Error>(look.map(|file| file.changed_mark()))
            };
            let (before, modified) = (changed()?, std::fs::metadata(&path)?.modified()?);
            let bound = Instant::now() + Duration::from_secs(2);
            loop {
                let mut file = std::fs::OpenOptions::new().write(true).open(&path)?;
                file.write_all(edited.as_bytes())?;
                file.set_modified(modified)?;
                drop(file);
                let now_moved = changed()? != before;
                if now_moved || Instant::now() >= bound {
                    *moved.lock().unwrap() = Some(now_moved);
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });

    let outcome = fixture.records.reprove(&done, DONE.as_bytes());
    assert_eq!(
        *moved.lock().unwrap(),
        Some(true),
        "the write moved the record's change time within its bound"
    );
    assert_eq!(
        answer(&outcome),
        "unknown",
        "written in place after the barrier read it: {outcome:?}"
    );
    assert_eq!(
        bytes_at(&fixture, &done).as_deref(),
        Some(edited.as_bytes())
    );
    let other = fixture.records.reprove(&done, DONE.as_bytes());
    assert_eq!(answer(&other), "not done", "bytes the name does not hold");
    assert_done(fixture.records.reprove(&done, edited.as_bytes()));
}

/// A store proves nothing, and counts nothing it remembers, while the path
/// it is registered at holds another directory than the one it opened: an
/// open record is not removed past an envelope the store remembers as
/// proved, an envelope read there is answered as uncertain, and nothing is
/// remembered of a proof that failed so. A creation, a replacement, a
/// removal and an absence proof that are under way when the directory is
/// replaced have their effect in the directory the store opened, and none
/// of them is done. With its own directory at its path the store proves,
/// remembers and removes.
#[test]
fn a_store_whose_directory_is_replaced_at_its_path_proves_nothing() {
    let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let intent = record(OPEN_FILE);
    // A store that wrote its envelope, and so remembers it, and one that
    // holds an envelope another process left.
    let wrote = fixture(&[(&open, OPEN_FILE.as_bytes())]);
    assert_done(wrote.store.hold(&intent, &[], &[debt()]));
    let found = fixture(&[(&open, OPEN_FILE.as_bytes()), (&held, HELD_DEBT.as_bytes())]);

    // Another program renames the store's directory aside and makes one at
    // its path. A directory that a process holds open, as a store holds its
    // root, is renamed so on Unix alone.
    #[cfg(unix)]
    {
        use std::sync::atomic::{AtomicBool, Ordering};

        let replace = |root: &std::path::Path| {
            let aside = root.with_extension("aside");
            std::fs::rename(root, &aside)?;
            std::fs::create_dir(root)?;
            Ok::<_, io::Error>(aside)
        };
        let put_back = |root: &std::path::Path| {
            let aside = root.with_extension("aside");
            assert!(aside.is_dir(), "the store's directory was renamed aside");
            std::fs::remove_dir(root).unwrap();
            std::fs::rename(&aside, root).unwrap();
        };
        // How `call` answers where the directory is replaced once, as the
        // store reaches `stage` for `item`.
        let replaced_at =
            |fixture: &Fixture, stage: Stage, item: &str, call: &dyn Fn() -> &'static str| {
                let root = fixture.records.root().to_path_buf();
                let _replacing = move_hooks::observe({
                    let (root, item) = (root.clone(), item.to_string());
                    let once = AtomicBool::new(true);
                    move |reached| {
                        let ours = reached.scope == root && reached.item == item;
                        let at = ours && reached.point == Point::Store(stage);
                        if at && once.swap(false, Ordering::SeqCst) {
                            replace(&root)?;
                        }
                        Ok(())
                    }
                });
                let answered = call();
                put_back(&root);
                answered
            };

        let root = wrote.records.root().to_path_buf();
        replace(&root).unwrap();
        let removal = wrote.store.remove_open(&intent);
        let left = std::fs::read(root.with_extension("aside").join(&open)).ok();
        put_back(&root);

        let root = found.records.root().to_path_buf();
        replace(&root).unwrap();
        let read = found.store.open_intents().unwrap();
        put_back(&root);

        let step = &steps()[0];
        let moving = held_rel(OPEN_EXT4_ID);
        let released = held_with(|wire| {
            for path in &mut wire.paths {
                path.phase = HeldPhase::Released;
            }
            wire.private_pending.clear();
        });
        let creating = fixture(&[(&open, OPEN_FILE.as_bytes())]);
        let creation = replaced_at(&creating, Stage::NewEnd, &held, &|| {
            answer(&creating.store.hold(&intent, &[], &[debt()]))
        });
        let replacing = fixture(&[(&moving, &step.from.bytes)]);
        let replacement = replaced_at(&replacing, Stage::SwapEnd, &moving, &|| {
            answer(&(step.take)(&replacing.store, &step.from))
        });
        let removing = fixture(&[(&open, OPEN_FILE.as_bytes())]);
        let unlinking = replaced_at(&removing, Stage::UnlinkDirSync, "moves", &|| {
            answer(&removing.store.remove_open(&intent))
        });
        let proving = fixture(&[(&moving, &released.bytes)]);
        let absence = replaced_at(&proving, Stage::UnlinkDirSync, "", &|| {
            answer(&proving.store.remove_held(&released))
        });

        assert_eq!(
            (
                answer(&removal),
                read.held.len(),
                ids(&read.uncertain),
                [creation, replacement, unlinking, absence]
            ),
            ("not done", 0, vec![(OPEN_FILE_ID, false)], ["unknown"; 4]),
            "(a removal past an envelope remembered, the envelopes proved, the records \
             uncertain, [a creation, a replacement, a removal, an absence proof under way]) \
             with another directory at the store's path: {removal:?}"
        );
        assert_eq!(
            left.as_deref(),
            Some(OPEN_FILE.as_bytes()),
            "the open record stays in the directory the store opened"
        );
        assert_eq!(
            bytes_at(&proving, &moving).as_ref(),
            Some(&released.bytes),
            "no envelope is removed past an absence that was not proved"
        );
        let outcome = found.store.remove_open(&intent);
        assert!(
            matches!(outcome, Outcome::NotDone(_)),
            "nothing is remembered of a proof that failed: {outcome:?}"
        );
    }

    assert_done(wrote.store.remove_open(&intent));
    assert_eq!(bytes_at(&wrote, &open), None);
    let read = found.store.open_intents().unwrap();
    assert_eq!(read.held, [envelope(HELD_DEBT)]);
    assert_done(found.store.remove_open(&intent));
    assert_eq!(bytes_at(&found, &open), None);
}

/// A write of a record is done only with the file it synced at the record's
/// name. A file of the same bytes that another program renames over the
/// name once the write gave it, before the write reads its record back, is
/// another file, which nothing synced: the write is not done, nothing is
/// remembered of it, so the open record beside it stays, and the same write
/// again proves the file it finds by a barrier of its own. So for a
/// creation and for a replacement.
#[test]
fn a_write_is_done_only_with_the_file_it_synced_at_its_name() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // Another program renames a file of `bytes` over `rel`, once, as the
    // store reaches `stage` for it.
    fn swapped_at(
        fixture: &Fixture,
        stage: Stage,
        rel: &str,
        bytes: &[u8],
    ) -> move_hooks::Observing {
        let root = fixture.records.root().to_path_buf();
        let (rel, bytes) = (rel.to_string(), bytes.to_vec());
        let once = AtomicBool::new(true);
        move_hooks::observe(move |reached| {
            let ours = reached.scope == root && reached.item == rel;
            let at = ours && reached.point == Point::Store(stage);
            if at && once.swap(false, Ordering::SeqCst) {
                let beside = root.join(&rel).with_extension("beside");
                std::fs::write(&beside, &bytes)?;
                std::fs::rename(&beside, root.join(&rel))?;
            }
            Ok(())
        })
    }
    let proved_afresh = |rel: &str, durable: Transition| {
        vec![
            stage(Stage::ProveRead, rel),
            stage(Stage::ProveFileSync, rel),
            stage(Stage::ProveDirSync, "moves-held"),
            stage(Stage::ProveClimbSync, "moves-held"),
            stage(Stage::ProveEnd, rel),
            (Point::Durable(durable), rel.to_string()),
        ]
    };
    let mut stages = CREATION.to_vec();
    stages.extend(REPLACEMENT);
    stages.extend(PROOF);

    let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let intent = record(OPEN_FILE);
    let envelope = envelope_of(&intent, &[], &[debt()]).expect("the envelope the creation writes");
    let creating = fixture(&[(&open, OPEN_FILE.as_bytes())]);
    let created = {
        let _swapping = swapped_at(&creating, Stage::NewEnd, &held, &envelope.bytes);
        creating.store.hold(&intent, &[], &[debt()])
    };

    let (folder, moving) = (open_rel(OPEN_EXT4_ID), held_rel(OPEN_EXT4_ID));
    let moved = record(OPEN_EXT4);
    let step = &steps()[0];
    let replacing = fixture(&[(&folder, OPEN_EXT4.as_bytes()), (&moving, &step.from.bytes)]);
    let replaced = {
        let _swapping = swapped_at(&replacing, Stage::SwapEnd, &moving, &step.to.bytes);
        (step.take)(&replacing.store, &step.from)
    };

    assert_eq!(
        (answer(&created), answer(&replaced)),
        ("unknown", "unknown"),
        "(a creation, a replacement) whose record another file took the place of before it \
         was read back"
    );

    let removal = creating.store.remove_open(&intent);
    assert!(
        matches!(removal, Outcome::NotDone(_)),
        "nothing is remembered of the creation: {removal:?}"
    );
    assert_eq!(
        bytes_at(&creating, &open).as_deref(),
        Some(OPEN_FILE.as_bytes())
    );
    let log = logged(&creating);
    let written = assert_done(creating.store.hold(&intent, &[], &[debt()]));
    assert_eq!(written, envelope);
    assert_eq!(
        kept(&log, &stages),
        proved_afresh(&held, Transition::DebtRecorded),
        "the creation again proves the file it finds"
    );
    assert_done(creating.store.remove_open(&intent));

    let removal = replacing.store.remove_open(&moved);
    assert!(
        matches!(removal, Outcome::NotDone(_)),
        "nothing is remembered of the replacement: {removal:?}"
    );
    assert_eq!(
        bytes_at(&replacing, &folder).as_deref(),
        Some(OPEN_EXT4.as_bytes())
    );
    let log = logged(&replacing);
    let written = assert_done((step.take)(&replacing.store, &step.from));
    assert_eq!(written, step.to);
    assert_eq!(
        kept(&log, &stages),
        proved_afresh(&moving, step.durable),
        "the replacement again proves the file it finds"
    );
    assert_done(replacing.store.remove_open(&moved));
}

/// A scan's proof of a record does not take the place of what a write of
/// that record left remembered while the scan was under way. A step taken
/// on an envelope once the scan has proved it, before the scan ends, leaves
/// its new envelope remembered: the open record beside it then goes with no
/// further proof.
#[test]
fn a_scan_does_not_forget_a_write_that_ended_during_its_barrier() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (open, first) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let second = held_rel(OPEN_EXT4_ID);
    assert!(first < second, "the scan proves {first} before {second}");
    let intent = record(OPEN_FILE);
    let owing = envelope(HELD_DEBT);
    let fixture = fixture(&[
        (&open, OPEN_FILE.as_bytes()),
        (&first, HELD_DEBT.as_bytes()),
        (&second, HELD_PATHS.as_bytes()),
    ]);
    let store = Arc::new(MoveStore::open(Arc::clone(&fixture.records)));

    // Once the first envelope's proof has ended and the second's has not,
    // the first envelope's owner takes a step.
    let stepped = Arc::new(Mutex::new(None));
    let _stepping = move_hooks::observe({
        let (root, second) = (fixture.records.root().to_path_buf(), second.clone());
        let (store, owing, stepped) = (Arc::clone(&store), owing.clone(), Arc::clone(&stepped));
        let once = AtomicBool::new(true);
        move |reached| {
            let end = reached.point == Point::Store(Stage::ProveEnd);
            let ours = reached.scope == root && reached.item == second && end;
            if ours && once.swap(false, Ordering::SeqCst) {
                let outcome = store.clear_private_debt(&owing, DEBT_PATH);
                *stepped.lock().unwrap() = Some(outcome);
            }
            Ok(())
        }
    });
    let read = store.open_intents().unwrap();
    let stepped = stepped.lock().unwrap().take();
    assert_eq!(
        (stepped.as_ref().map(answer), read.held.len()),
        (Some("done"), 2),
        "(the step taken during the scan, the envelopes the scan proved)"
    );
    let cleared = stepped.map(assert_done);
    assert_eq!(
        bytes_at(&fixture, &first),
        cleared.map(|cleared| cleared.bytes),
        "the step's envelope is at the name"
    );

    let removal = store.remove_open(&intent);
    assert_eq!(
        answer(&removal),
        "done",
        "the step's envelope is still the one remembered: {removal:?}"
    );
    assert_eq!(bytes_at(&fixture, &open), None);
}

/// What a store remembers as proved at a name is remembered of one file. A
/// file of the same bytes that another program puts at the name by a rename
/// is another file, with nothing saying it is on stable storage: the open
/// record beside it does not go on its account, and the write that finds it
/// there proves it by a barrier of its own before it is done.
#[test]
fn a_file_of_the_same_bytes_renamed_over_a_proved_record_is_proved_afresh() {
    let (open, held) = (open_rel(OPEN_FILE_ID), held_rel(OPEN_FILE_ID));
    let intent = record(OPEN_FILE);
    let fixture = fixture(&[(&open, OPEN_FILE.as_bytes())]);
    let root = fixture.records.root().to_path_buf();
    let written = assert_done(fixture.store.hold(&intent, &[], &[debt()]));

    let beside = root.join(&held).with_extension("beside");
    std::fs::write(&beside, &written.bytes).unwrap();
    std::fs::rename(&beside, root.join(&held)).unwrap();
    assert_eq!(bytes_at(&fixture, &held).as_ref(), Some(&written.bytes));

    let removal = fixture.store.remove_open(&intent);
    let log = logged(&fixture);
    let again = fixture.store.hold(&intent, &[], &[debt()]);
    let mut stages = CREATION.to_vec();
    stages.extend(PROOF);
    let proved_afresh = vec![
        stage(Stage::ProveRead, &held),
        stage(Stage::ProveFileSync, &held),
        stage(Stage::ProveDirSync, "moves-held"),
        stage(Stage::ProveClimbSync, "moves-held"),
        stage(Stage::ProveEnd, &held),
        (Point::Durable(Transition::DebtRecorded), held.clone()),
    ];
    assert_eq!(
        (answer(&removal), kept(&log, &stages)),
        ("not done", proved_afresh),
        "(the open record's removal past the other file, what the same write reached then): \
         {removal:?}"
    );
    assert_eq!(assert_done(again), written);
    assert_eq!(
        bytes_at(&fixture, &open).as_deref(),
        Some(OPEN_FILE.as_bytes()),
        "the open record stayed"
    );
    assert_done(fixture.store.remove_open(&intent));
    assert_eq!(
        bytes_at(&fixture, &open),
        None,
        "it goes once the file is proved"
    );
}

/// A prune is done only once the absence of every record it unlinked, in
/// that call or in one before it, is on stable storage. A call that unlinks
/// a record and fails at its directory's sync is not done. The next call
/// finds nothing due and syncs the directory all the same: it is not done
/// while that sync fails, and done, with nothing removed, once it succeeds.
/// Where the directory is not there, nothing was ever removed in it, and
/// nothing is synced or made.
#[test]
fn a_prune_with_nothing_due_syncs_what_an_earlier_one_unlinked() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let done = open_rel(DONE_ID);
    let fixture = fixture(&[(&done, DONE.as_bytes())]);
    let completed = record(DONE).wire.completed_at;
    let due = UNIX_EPOCH
        + Duration::from_millis(completed.expect("a done record says when it completed"))
        + Duration::from_secs(7 * 24 * 60 * 60);

    let failing = Arc::new(AtomicBool::new(true));
    let _sync_fails = move_hooks::observe({
        let (root, failing) = (fixture.records.root().to_path_buf(), Arc::clone(&failing));
        move |reached| {
            let sync = reached.point == Point::Store(Stage::UnlinkDirSync);
            let ours = reached.scope == root && reached.item == "moves" && sync;
            if ours && failing.load(Ordering::SeqCst) {
                return Err(io::Error::other("injected failure"));
            }
            Ok(())
        }
    });

    let first = fixture.store.prune_done(due);
    let unlinked = bytes_at(&fixture, &done).is_none();
    let log = logged(&fixture);
    let second = fixture.store.prune_done(due);
    let second_reached = kept(&log, &REMOVAL);
    drop(log);
    failing.store(false, Ordering::SeqCst);
    let log = logged(&fixture);
    let third = fixture.store.prune_done(due);
    let third_reached = kept(&log, &REMOVAL);

    assert_eq!(
        (answer(&first), answer(&second), answer(&third)),
        ("unknown", "unknown", "done"),
        "(the call that unlinked and failed at the sync, the next while the sync fails, the \
         one after): {first:?}, {second:?}, {third:?}"
    );
    assert!(unlinked, "the first call unlinked the record");
    let synced = [stage(Stage::UnlinkDirSync, "moves")];
    assert_eq!(second_reached, synced, "nothing due, and the sync is tried");
    assert_eq!(
        third_reached, synced,
        "nothing due, and the directory synced"
    );
    assert!(matches!(third, Outcome::Done(0)), "{third:?}");

    let unused = self::fixture(&[]);
    let log = logged(&unused);
    let outcome = unused.store.prune_done(due);
    assert!(matches!(outcome, Outcome::Done(0)), "{outcome:?}");
    assert_eq!(log.entries(), [], "no directory to sync");
    assert!(!unused.records.root().join("moves").exists());
}

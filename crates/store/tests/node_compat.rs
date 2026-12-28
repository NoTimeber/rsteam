//! 数据格式和 Node 版相同:用它自己的代码造一份假数据(tests/fixture,见 make-node-fixture.mjs),看这边能不能直接打开。

use std::path::PathBuf;

use store::proxies::Binding;
use store::{Error, Store};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixture")
}

fn temp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn opens_data_from_the_node_version() {
    let home = temp("node");
    std::fs::create_dir_all(home.join("data")).unwrap();
    std::fs::create_dir_all(home.join("secrets")).unwrap();
    std::fs::copy(fixture().join("steam-tools.db"), home.join("data/steam-tools.db")).unwrap();
    std::fs::copy(fixture().join("fake-master.key"), home.join("secrets/master.key")).unwrap();
    let store = Store::open(&home).unwrap();

    let accounts = store.accounts().unwrap();
    assert_eq!(accounts[0].name, "Fake_One");
    assert_eq!(accounts[0].password, "假密码 1");
    assert_eq!(accounts[0].balance, Some(12.34));
    assert_eq!(accounts[1].name, "fake2");
    let group = &store.groups().unwrap()[0];
    assert_eq!(group.name, "主力");
    assert_eq!(store.group_members().unwrap()["fake_one"], group.id);
    assert_eq!(store.mafile_secrets("fake_one").unwrap().unwrap().identity_secret, "aWRlbnRpdHk=");
    assert_eq!(store.session("Fake_One").unwrap().unwrap().refresh_token, "假的.refresh.token");
    assert_eq!(store.want_online().unwrap(), ["Fake_One"]);
    let proxies = store.proxies().unwrap();
    assert_eq!(proxies.proxies[0].password, "p:w");
    assert!(matches!(&proxies.accounts["fake2"], Binding::Bind { proxy_ids, .. } if proxy_ids.len() == 1));
}

#[test]
fn refuses_to_replace_a_lost_master_key() {
    let home = temp("lost-key");
    drop(Store::open(&home).unwrap());
    drop(Store::open(&home).unwrap());
    std::fs::remove_file(home.join("secrets/master.key")).unwrap();
    assert!(matches!(Store::open(&home), Err(Error::Missing(_))));
}

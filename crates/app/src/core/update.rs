//! 软件更新:到 GitHub 看有没有新版本,下载、核对,替换 exe。只动 exe,不碰旁边的数据。

use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use steam::web;
use tokio_util::sync::CancellationToken;

use super::{Core, Event, pool};

/// Release 里的附件名。已经发出去的版本只认这个名字,改了它们就更新不了
const EXE: &str = "rsteam.exe";
const OLD: &str = "-旧版";
/// 比这还大的一定不对
const SIZE_MAX: u64 = 200 * 1024 * 1024;
const NOTES_MAX: usize = 4000;
/// 自动写的更新内容和固定的说明之间用这个隔开,见 .github/workflows/exe.yml
const NOTES_END: &str = "---";
const PROGRESS_GAP: Duration = Duration::from_millis(200);
/// 新版的窗口出来多久还没崩,就算打得开
const SETTLED: Duration = Duration::from_secs(3);
/// 旧版可能还没完全退出,或者正被杀毒软件扫,删不掉就隔一会再试
const TIDY_GAP: Duration = Duration::from_secs(1);
const TIDY_TRIES: u32 = 30;
const PROXY_KEY: &str = "desktop.update.proxy";

/// 去哪里找新版本。
struct Source {
    list: String,
    /// 下载地址必须以这个开头
    files: String,
}

impl Source {
    /// 现在发布的都是预发布,`releases/latest` 里没有,所以要读整个列表。
    fn github() -> Self {
        Self {
            list: "https://api.github.com/repos/NoTimeber/rsteam/releases?per_page=20".to_owned(),
            files: "https://github.com/NoTimeber/rsteam/releases/download/".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u32, u32, u32);

impl Version {
    /// 只认 `0.1.0` 和 `v0.1.0` 这样的。
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.strip_prefix('v').unwrap_or(text).split('.').map(|part| part.parse().ok());
        let version = Self(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }

    fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("Cargo.toml 里的版本是三个数字")
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}.{}.{}", self.0, self.1, self.2)
    }
}

/// 一个可以更新到的版本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub version: Version,
    /// 更新内容;隔了几个版本就都列出来
    pub notes: String,
    pub size: u64,
    url: String,
    sha256: String,
}

#[cfg(test)]
impl Found {
    pub fn sample(notes: &str) -> Self {
        Self {
            version: Version(9, 1, 0),
            notes: notes.into(),
            size: 20 << 20,
            url: String::new(),
            sha256: String::new(),
        }
    }
}

pub enum UpdateEvent {
    /// 查完了;没有新版本是 `None`
    Checked(Result<Option<Found>, String>),
    /// 下载了多少字节
    Progress(u64),
    /// 下载并核对完了
    Downloaded(Result<(), String>),
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    body: Option<String>,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    /// GitHub 收到文件时算的,形如 `sha256:…`
    digest: Option<String>,
    browser_download_url: String,
}

impl Core {
    /// 更新用哪个代理;空的是跟随系统。
    pub fn update_proxy(&self) -> String {
        self.store().setting(PROXY_KEY).ok().flatten().unwrap_or_default()
    }

    pub fn set_update_proxy(&self, id: &str) -> store::Result<()> {
        self.store().set_setting(PROXY_KEY, &id)
    }

    /// 选的代理删了或停用了,就跟随系统。
    fn update_route(&self) -> Option<steam::transport::Proxy> {
        let id = self.update_proxy();
        let config = self.store().proxies().ok()?;
        config.find(&id).filter(|proxy| proxy.enabled).map(|proxy| pool::endpoint(proxy, 1))
    }

    pub fn check_update(&mut self) {
        let (shared, proxy) = (Arc::clone(&self.shared), self.update_route());
        self.spawn(async move {
            let result = check(&Source::github(), proxy.as_ref(), Version::current()).await;
            shared.send(Event::Update(UpdateEvent::Checked(result)));
        });
    }

    /// 窗口出来了就调用:新版打得开,更新时换下来的旧版就不留了。这次删不掉,下次打开再删。
    pub fn tidy_update(&mut self) {
        let Ok(running) = std::env::current_exe() else { return };
        self.spawn(async move {
            tokio::time::sleep(SETTLED).await;
            for _ in 0..TIDY_TRIES {
                if tidy(&running) {
                    return;
                }
                tokio::time::sleep(TIDY_GAP).await;
            }
        });
    }

    /// 下载到 exe 旁边并核对,还不替换。
    pub fn download_update(&mut self, found: Found, stop: CancellationToken) {
        let (shared, proxy) = (Arc::clone(&self.shared), self.update_route());
        self.spawn(async move {
            let progress = |got| shared.send(Event::Update(UpdateEvent::Progress(got)));
            let result = match std::env::current_exe() {
                Ok(exe) => download(proxy.as_ref(), &found, &downloaded(&exe), &stop, progress).await,
                Err(error) => Err(format!("找不到正在运行的 exe：{error}")),
            };
            shared.send(Event::Update(UpdateEvent::Downloaded(result)));
        });
    }
}

async fn check(
    source: &Source,
    proxy: Option<&steam::transport::Proxy>,
    current: Version,
) -> Result<Option<Found>, String> {
    let client = web::file_client(proxy).map_err(|error| web::explain(&error))?;
    let request = client.get(&source.list).header("Accept", "application/vnd.github+json");
    let reply = request.send().await.map_err(|error| web::explain(&error))?;
    match reply.status().as_u16() {
        200 => {}
        403 | 429 => return Err("GitHub 限制了这个网络的查询次数，过一会再试".to_owned()),
        status => return Err(format!("GitHub 回了 HTTP {status}")),
    }
    let releases: Vec<Release> = reply.json().await.map_err(|error| web::explain(&error))?;
    Ok(pick(&releases, &source.files, current))
}

/// 比现在新的里面最新的一个。exe 还没传完、没有校验值的不算。
fn pick(releases: &[Release], files: &str, current: Version) -> Option<Found> {
    let mut newer: Vec<(Version, &Release)> = releases
        .iter()
        .filter(|release| !release.draft)
        .filter_map(|release| Some((Version::parse(&release.tag_name)?, release)))
        .filter(|(version, _)| *version > current)
        .collect();
    newer.sort_by_key(|(version, _)| std::cmp::Reverse(*version));
    let (at, asset, sha256) = newer.iter().enumerate().find_map(|(at, (_, release))| {
        let asset = release.assets.iter().find(|asset| asset.name == EXE && asset.state == "uploaded")?;
        let sha256 = asset.digest.as_deref()?.strip_prefix("sha256:")?;
        let usable =
            sha256.len() == 64 && (1..=SIZE_MAX).contains(&asset.size) && asset.browser_download_url.starts_with(files);
        usable.then_some((at, asset, sha256))
    })?;
    let newer = &newer[at..];
    let mut notes = String::new();
    for (version, release) in newer {
        let body = release.body.as_deref().unwrap_or_default();
        let lines: Vec<&str> = body.lines().map(str::trim_end).take_while(|line| *line != NOTES_END).collect();
        if newer.len() > 1 {
            notes.push_str(&format!("{version}\n"));
        }
        notes.push_str(lines.join("\n").trim());
        notes.push_str("\n\n");
    }
    Some(Found {
        version: newer[0].0,
        notes: notes.trim().chars().take(NOTES_MAX).collect(),
        size: asset.size,
        url: asset.browser_download_url.clone(),
        sha256: sha256.to_ascii_lowercase(),
    })
}

/// 没下完、对不上或取消了,都不留下文件。
async fn download(
    proxy: Option<&steam::transport::Proxy>,
    found: &Found,
    path: &Path,
    stop: &CancellationToken,
    progress: impl Fn(u64),
) -> Result<(), String> {
    let result = tokio::select! {
        result = fetch(proxy, found, path, progress) => result,
        () = stop.cancelled() => Err("已取消下载".to_owned()),
    };
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

async fn fetch(
    proxy: Option<&steam::transport::Proxy>,
    found: &Found,
    path: &Path,
    progress: impl Fn(u64),
) -> Result<(), String> {
    let client = web::file_client(proxy).map_err(|error| web::explain(&error))?;
    let mut reply = client.get(&found.url).send().await.map_err(|error| web::explain(&error))?;
    if !reply.status().is_success() {
        return Err(format!("GitHub 回了 HTTP {}", reply.status().as_u16()));
    }
    let unsaved = |error: std::io::Error| format!("新版本存不到 exe 旁边：{error}");
    let mut file = File::create(path).map_err(unsaved)?;
    let (mut hash, mut got, mut told) = (Sha256::new(), 0, Instant::now());
    // 边下边写边算,不整个放在内存里
    while let Some(chunk) = reply.chunk().await.map_err(|error| format!("下载断了：{}", web::explain(&error)))? {
        got += chunk.len() as u64;
        if got > found.size {
            break;
        }
        hash.update(&chunk);
        file.write_all(&chunk).map_err(unsaved)?;
        if told.elapsed() >= PROGRESS_GAP {
            told = Instant::now();
            progress(got);
        }
    }
    file.sync_all().map_err(unsaved)?;
    if got != found.size || format!("{:x}", hash.finalize()) != found.sha256 {
        return Err("下载的文件不完整，校验没通过，已经删掉，可以再试一次".to_owned());
    }
    Ok(())
}

/// 下载时先放在哪;和 exe 在同一个文件夹,换上去只要改名。
fn downloaded(exe: &Path) -> PathBuf {
    names(exe).0.with_extension("exe.download")
}

/// 平时用的 exe、更新时临时留着的旧版。正在运行的就是旧版时也一样。
fn names(running: &Path) -> (PathBuf, PathBuf) {
    let stem = running.file_stem().unwrap_or_default().to_string_lossy();
    let stem = stem.strip_suffix(OLD).unwrap_or(&stem);
    (running.with_file_name(format!("{stem}.exe")), running.with_file_name(format!("{stem}{OLD}.exe")))
}

/// 删掉更新时换下来的旧版;不用再试了就是 true。正在运行的就是旧版时不动,那是新版打不开换回来的。
fn tidy(running: &Path) -> bool {
    let (_, old) = names(running);
    running == old || !old.exists() || fs::remove_file(&old).is_ok()
}

#[derive(Debug)]
struct Placed {
    exe: PathBuf,
    old: PathBuf,
}

/// 把下载好的换上去,原来的先改名留着,新版打得开之后由 [`tidy`] 删掉。正在运行的 exe 不能覆盖,但可以改名。换不了就保持原样。
fn place(running: &Path) -> Result<Placed, String> {
    let (exe, old) = names(running);
    let new = downloaded(running);
    if !new.is_file() {
        return Err("下载好的新版本不见了，可能被杀毒软件删了，重新下载一次".to_owned());
    }
    // 正在用旧版(新版打不开,换回来过):它本身就是留底,直接换掉打不开的那个
    if running != old {
        fs::rename(&exe, &old).map_err(|error| format!("旧版 exe 改不了名：{error}"))?;
    }
    if let Err(error) = fs::rename(&new, &exe) {
        if running != old {
            let _ = fs::rename(&old, &exe);
        }
        return Err(format!("新版本换不上去：{error}"));
    }
    Ok(Placed { exe, old })
}

/// 窗口关掉之后要打开的新版本。
static LAUNCH: OnceLock<Placed> = OnceLock::new();

/// 换上新版;之后关窗口,由 [`launch`] 打开它。
pub fn install() -> Result<(), String> {
    let running = std::env::current_exe().map_err(|error| format!("找不到正在运行的 exe：{error}"))?;
    let placed = place(&running)?;
    let _ = LAUNCH.set(placed);
    Ok(())
}

/// 窗口关了、数据库也关好之后调用:换过新版就打开它。
pub fn launch() {
    let Some(Placed { exe, old }) = LAUNCH.get() else { return };
    if Command::new(exe).spawn().is_err() {
        // 新版起不来(比如被杀毒软件拦了),换回旧版
        let _ = fs::copy(old, exe);
        let _ = Command::new(exe).spawn().or_else(|_| Command::new(old).spawn());
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    const FILES: &str = "https://github.com/NoTimeber/rsteam/releases/download/";

    fn release(tag: &str, body: &str) -> Value {
        json!({"tag_name": tag, "draft": false, "prerelease": true, "body": body, "assets": [{
            "name": EXE, "state": "uploaded", "size": 5, "digest": format!("sha256:{}", "a".repeat(64)),
            "browser_download_url": format!("{FILES}{tag}/{EXE}"),
        }]})
    }

    fn pick_from(releases: Value, current: &str) -> Option<Found> {
        let releases: Vec<Release> = serde_json::from_value(releases).unwrap();
        pick(&releases, FILES, Version::parse(current).unwrap())
    }

    #[test]
    fn versions_compare_as_numbers() {
        let version = |text| Version::parse(text).unwrap();
        assert!(version("v0.10.0") > version("0.9.9"));
        assert_eq!(version("v1.2.3").to_string(), "v1.2.3");
        for bad in ["", "v1", "1.2", "1.2.3.4", "v1.2.3-beta", "vv1.2.3"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        Version::current();
    }

    #[test]
    fn picks_the_newest_and_joins_the_notes() {
        let list = || {
            json!([
                release("v0.2.0", "- 二\r\n\r\n---\r\n\r\n固定的说明"),
                release("v0.10.0", "- 十"),
                release("v0.1.0", "- 一"),
                release("nightly", "- 不认识"),
            ])
        };
        let found = pick_from(list(), "0.1.0").unwrap();
        assert_eq!((found.version.to_string().as_str(), found.size), ("v0.10.0", 5));
        assert_eq!(found.notes, "v0.10.0\n- 十\n\nv0.2.0\n- 二");
        assert_eq!(pick_from(json!([release("v0.2.0", "- 二\n---\n说明")]), "0.1.0").unwrap().notes, "- 二");
        assert_eq!(pick_from(list(), "0.10.0"), None);
        assert_eq!(pick_from(json!([]), "0.1.0"), None);
    }

    #[test]
    fn unfinished_or_strange_releases_are_skipped() {
        for (field, value) in [
            ("name", json!("other.exe")),
            ("state", json!("starter")),
            ("digest", Value::Null),
            ("digest", json!("sha256:12")),
            ("size", json!(SIZE_MAX + 1)),
            ("browser_download_url", json!("https://example.com/rsteam.exe")),
        ] {
            let mut bad = release("v0.3.0", "");
            bad["assets"][0][field] = value;
            assert_eq!(pick_from(json!([bad]), "0.1.0"), None, "{field}");
            let found = pick_from(json!([bad, release("v0.2.0", "")]), "0.1.0").unwrap();
            assert_eq!(found.version, Version(0, 2, 0), "{field}");
        }
        let mut draft = release("v0.3.0", "");
        draft["draft"] = json!(true);
        assert_eq!(pick_from(json!([draft]), "0.1.0"), None);
    }

    /// 每个连接都回同样的内容;`hang` 是回完不关。
    async fn serve(head: String, body: Vec<u8>, hang: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                if hang {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            }
        });
        address
    }

    fn ok(length: usize) -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n")
    }

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("steam-tools-update-{name}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[tokio::test]
    async fn the_list_is_read_and_failures_are_explained() {
        let list = json!([release("v0.2.0", "- 新")]).to_string();
        let source = |list| Source { list, files: FILES.to_owned() };
        let current = Version(0, 1, 0);
        let good = source(serve(ok(list.len()), list.into_bytes(), false).await);
        assert_eq!(check(&good, None, current).await.unwrap().unwrap().notes, "- 新");
        let head = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned();
        let limited = source(serve(head, Vec::new(), false).await);
        assert!(check(&limited, None, current).await.unwrap_err().contains("限制"));
        assert!(check(&source("http://127.0.0.1:1/".into()), None, current).await.is_err());
    }

    #[tokio::test]
    async fn only_a_complete_file_is_kept() {
        let folder = folder("download");
        let path = folder.join("new.download");
        let body = vec![7_u8; 300_000];
        let sha256 = format!("{:x}", Sha256::digest(&body));
        let found = |url, size: usize, sha256: &str| Found {
            url,
            size: size as u64,
            sha256: sha256.to_owned(),
            ..Found::sample("")
        };
        let run = CancellationToken::new();
        let url = serve(ok(body.len()), body.clone(), false).await;
        download(None, &found(url.clone(), body.len(), &sha256), &path, &run, |_| {}).await.unwrap();
        assert_eq!(fs::read(&path).unwrap(), body);
        for bad in [
            found(url.clone(), body.len(), &"0".repeat(64)),
            found(url.clone(), body.len() - 1, &sha256),
            found(url, body.len() + 1, &sha256),
            // 说好的长度没传完就断了
            found(serve(ok(body.len() + 9), body.clone(), false).await, body.len() + 9, &sha256),
        ] {
            assert!(download(None, &bad, &path, &run, |_| {}).await.is_err());
            assert!(!path.exists());
        }
        let slow = found(serve(ok(body.len() + 9), body.clone(), true).await, body.len() + 9, &sha256);
        let stop = CancellationToken::new();
        let later = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            later.cancel();
        });
        assert_eq!(download(None, &slow, &path, &stop, |_| {}).await.unwrap_err(), "已取消下载");
        assert!(!path.exists());
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn the_old_exe_goes_once_the_new_one_works() {
        let folder = folder("place");
        let file = |name: &str| folder.join(name);
        let read = |name: &str| fs::read_to_string(file(name)).unwrap();
        fs::write(file(EXE), "1").unwrap();
        fs::create_dir_all(file("data")).unwrap();
        fs::write(file("data").join("steam-tools.db"), "数据").unwrap();

        assert!(place(&file(EXE)).is_err(), "没下载好");
        assert_eq!(read(EXE), "1");

        fs::write(downloaded(&file(EXE)), "2").unwrap();
        assert_eq!(place(&file(EXE)).unwrap().exe, file(EXE));
        assert_eq!((read(EXE), read("rsteam-旧版.exe")), ("2".into(), "1".into()));

        // 上次的旧版没删掉也能再更新
        fs::write(downloaded(&file(EXE)), "3").unwrap();
        place(&file(EXE)).unwrap();
        assert_eq!((read(EXE), read("rsteam-旧版.exe")), ("3".into(), "2".into()));

        // 3 打不开,用户开着旧版 2 更新到 4
        let old = file("rsteam-旧版.exe");
        fs::write(downloaded(&old), "4").unwrap();
        assert_eq!(place(&old).unwrap().exe, file(EXE));
        assert_eq!((read(EXE), read("rsteam-旧版.exe")), ("4".into(), "2".into()));

        // 开着旧版时不删,打开新版才删
        assert!(tidy(&old) && old.exists());
        assert!(tidy(&file(EXE)));
        assert!(tidy(&file(EXE)), "没有旧版");

        let mut left: Vec<_> = fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["data", "rsteam.exe"]);
        assert_eq!(read("data/steam-tools.db"), "数据");
        fs::remove_dir_all(&folder).unwrap();
    }

    proptest::proptest! {
        /// 不管正在运行的是哪一份,算出来的都是同样两个文件名(59c4cec)。
        #[test]
        fn names_do_not_drift(stem in "[a-zA-Z0-9工具箱 ._-]{1,12}") {
            let pair = names(&Path::new("C:/x").join(format!("{stem}.exe")));
            proptest::prop_assert_eq!(&names(&pair.0), &pair);
            proptest::prop_assert_eq!(&names(&pair.1), &pair);
            proptest::prop_assert!(pair.0 != pair.1);
        }

        /// 只会更新到更新的、传完了的、有校验值的里面最新的那个,绝不降级。
        #[test]
        fn updates_only_go_forward(
            list in proptest::collection::vec((0..3_u32, 0..3_u32, 0..3_u32, 0..4_u8), 0..8), now in (0..3_u32, 0..3_u32, 0..3_u32),
        ) {
            let current = Version(now.0, now.1, now.2);
            let releases = list.iter().map(|(a, b, c, flaw)| {
                let mut one = release(&format!("v{a}.{b}.{c}"), "");
                match flaw {
                    1 => one["draft"] = json!(true),
                    2 => one["assets"][0]["state"] = json!("starter"),
                    3 => one["assets"][0]["digest"] = Value::Null,
                    _ => {}
                }
                one
            });
            let found = pick_from(Value::Array(releases.collect()), &format!("{}.{}.{}", now.0, now.1, now.2));
            let good = list.iter().filter(|one| one.3 == 0).map(|one| Version(one.0, one.1, one.2));
            proptest::prop_assert_eq!(found.map(|one| one.version), good.filter(|version| *version > current).max());
        }
    }
}

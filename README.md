# Rsteam

用 Rust 和 [CPUI](https://github.com/DEEIX-AI/cpui) 重写的 Steam 工具台,Windows 本地运行的单个 exe,不带 Node 和浏览器内核。功能从网页版 `steam-tools` 逐步迁移。

## 下载

到 [Releases](https://github.com/NoTimeber/rsteam/releases) 下载最新的 `rsteam.exe`,放进一个单独的文件夹再打开。账号数据存在它旁边的 `data`、`secrets` 和 `avatars` 文件夹,不要发给别人。以后有新版本,在软件里点「更新」就行。

从 v0.3.0 或更早的版本升级要手动下载这一次:把 `rsteam.exe` 放进原来的文件夹,删掉 `steam-tools.exe`。

## 开发

| 目录 | 内容 |
|---|---|
| `crates/app` | 界面和程序入口 |
| `crates/steam` | Steam 连接、CS2 / TF2 的 GC 消息、库存和市场 |
| `crates/uu` | 悠悠有品的接口:待发货、报价、上架改价、短信登录 |

```powershell
cargo test --workspace      # 测试
cargo build --release       # 生成 target/release/rsteam.exe
cargo run -p steam --example probe   # 匿名连一次 Steam
```

编译需要 Rust 和 Visual Studio 生成工具(C++)。

发版:改好 `Cargo.toml` 里的版本,把 `main` 和对应的标签(如 `v0.1.0`)一起推上去,GitHub Actions 会构建 exe 并放到 Release 里,更新内容写在 `.github/notes/标签名.md`,没写就用上一个标签以来的提交标题。

自动更新:软件打开时查一次 Release(包括预发布),用户点了更新才下载,按 GitHub 给的 SHA-256 核对后换掉 exe 并重启,原来的临时改名成 `rsteam-旧版.exe`,新版打开后自动删掉。0.3.0 和更早的版本只认以前的文件名 `steam-tools.exe`,要手动下载一次新版。标签要是 `v0.2.0` 这样的三个数字才会被认出来。

同一个数据文件夹只能开一个:开着时占住 `data/steam-tools.lock`,再打开会切到已经开着的窗口。数据分开的两份互不影响。

`crates/steam/tests/vectors.json` 是用网页版依赖的 GC 库编码的假数据,用来核对 Rust 这边编码、解码是否一致;重新生成:

```powershell
node crates/steam/tests/gen-vectors.cjs ../steam-tools crates/steam/tests/vectors.json
```

`crates/steam/data/market-names.tsv.gz` 是搜商品用的词库(英文名、中文名、市场编号),从网页版带的数据生成。中文名来自 [ByMykel/CSGO-API](https://github.com/ByMykel/CSGO-API)(MIT,见同目录的 `LICENSE-CSGO-API`),市场编号来自 [somespecialone/steam-market-ids](https://github.com/somespecialone/steam-market-ids)(WTFPL)。重新生成:

```powershell
node crates/steam/data/gen-market-names.mjs ../steam-tools crates/steam/data/market-names.tsv.gz
```

## 许可证

[MIT](LICENSE)。`crates/steam/data` 里的第三方数据按各自的许可证。

# 剪贴板

Flint 的插件：剪贴板历史管理器。记录你复制的文字与图片，标出复制时所在的应用，
支持关键字搜索、按来源筛选、点击写回、删除、置顶窗口，以及独立的全局快捷键
（macOS `⌥⌘V` / Windows `Ctrl+Alt+V`，可在 Flint 设置 →「插件快捷键」里改）。

## 隐私与权限

**插件会把所有复制内容保存在本机**——包括你可能复制的密码、验证码、私钥和图片——
存放在 Flint 的插件私有目录（`plugin-data/dev.flint.clipboard/blobs/`）里，
其他插件读不到，也不会上传到网络（插件没有网络能力）。保留最近 150 条，
超出淘汰最旧；图片原图与缩略图分别保存，总量受宿主配额限制。

安装前 Flint 会展示它申请的每一项能力：

| 能力 | 说明 |
| --- | --- |
| `clipboard.watch` | 持续读取你之后复制的每一项内容（包括密码、验证码和图片），并记录复制时所在的应用 |
| `clipboard.read` | 读取剪贴板内容，包括你复制的密码和验证码 |
| `clipboard.write` | 写回你点击的历史条目，改写剪贴板内容 |
| `storage.blob` | 在插件自己的目录里保存历史与图片 |
| `ui.window` | 打开自己的剪贴板窗口 |
| `ui.pin` | 把自己的窗口钉在屏幕最前面 |
| `hotkey` | 注册开关窗口的全局快捷键 |

## 安装

在 Flint 里搜「剪贴板」「clipboard」或 `clip` 回车，或命令行：

```bash
flint plugin install dev.flint.clipboard
```

## 使用

- 全局快捷键（默认 `⌥⌘V` / `Ctrl+Alt+V`）打开或聚焦窗口；也可在启动器搜索「剪贴板」。
- 窗口开着时，新复制的内容会实时出现在列表顶部，不用重开窗口。
- 顶部输入框按内容过滤文字条目；图片条目按来源应用名或「图片」匹配；输入或切换筛选会清掉上一条提示。
- 来源筛选 chips 与关键字同时生效（AND）：`全部` 加上历史里出现过的来源应用及条数。
- 点击条目写回剪贴板并提示「已复制到剪贴板」，不改变历史顺序；行内「删除」删掉记录及对应图片数据。
- 工具条「钉住 / 取消钉住」把窗口置顶在当前屏幕位置。

## 开发

宿主仓库：[JNNarrator/flint](https://github.com/JNNarrator/flint)

协议与开发指南见宿主仓库 `docs/插件开发.md`——插件只依赖 Spark Protocol
（`flint-protocol` crate），不链接宿主代码。

```bash
# 本地测试（e2e 用 SidecarProvider 模拟宿主能力）
cargo test
```

```toml
# plugin.toml 关键项
schema = "spark/1"
id = "dev.flint.clipboard"
entry = "flint-plugin-clipboard"
window = "detached"
capabilities = ["ui.window", "clipboard.read", "clipboard.write", "clipboard.watch", "storage.blob", "ui.pin", "hotkey"]
```

## 发布

1. 改 `Cargo.toml` 与 `plugin.toml` 的版本号，提交
2. 打 tag `v<版本>` 并推送：`.github/workflows/release.yml` 会在 GitHub Actions 上
   构建 macOS universal 与 Windows x86_64 两个 `.flintplugin`，附 `SHA256SUMS`
   上传到该 release
3. 在宿主仓库 `registry/plugins/dev.flint.clipboard.toml` 登记条目（版本、commit、
   各平台 asset 的 sha256），运行 `./scripts/build-registry.sh`

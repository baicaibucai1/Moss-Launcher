# 发布与签名

本文描述 Moss 启动器的 Windows tag 发布流程、GitHub 配置和发布产物校验。发布工作流位于 [`.github/workflows/ci.yml`](../.github/workflows/ci.yml)。

## 发布边界

- `windows` job 只有 `contents: read`，执行格式检查、测试、Clippy、前端构建、Tauri smoke build 和 Windows 安装包/CLI 构建。该 job 不注入 updater 私钥。
- `server-bridge` job 只有 `contents: read`，构建 Java 登录桥。
- `sign-release` job 只在 `v*` tag 上运行，并绑定受保护的 GitHub Environment `release`。它使用 Tauri CLI 签名、校验 `.sig`、生成 `latest.json` 和 `SHA256SUMS.txt`。
- `publish` job 只在 `v*` tag 上运行，权限只有 `contents: write`，负责创建 GitHub Release 并上传已校验的产物。
- 普通 push、PR 和不带 tag 的 `workflow_dispatch` 不读取签名 secrets，也不会运行 `sign-release` 或 `publish`。

tag 发布必须满足以下条件：

1. tag 名称是 `v` 加 `src-tauri/tauri.conf.json` 中的版本，例如 `v0.1.4`。
2. `package.json`、根 `Cargo.toml`、`src-tauri/Cargo.toml` 和 `src-tauri/tauri.conf.json` 的版本一致。
3. tag 指向的 commit 是受保护默认分支 `main` 的祖先。CI 在构建前执行 `git fetch origin main` 和 `git merge-base --is-ancestor`；不在 `main` 历史中的 tag 会直接失败。

## GitHub 配置

在仓库设置中把 `main` 设为受保护默认分支，并保护 `v*` tag。创建名为 `release` 的 GitHub Environment，配置 required reviewers（至少一名人工审批），并按需要把 deployment branches/tags 限制为受保护的 `v*` tag。

在 `release` Environment 中配置以下 Environment secrets，不要使用普通仓库级 secrets：

- `TAURI_SIGNING_PRIVATE_KEY`：Tauri updater 私钥的完整文本。`tauri signer sign` 要求这里是私钥字符串本身，不是文件路径；私钥必须与 `src-tauri/tauri.conf.json` 中的 `plugins.updater.pubkey` 配对。
- `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`：私钥密码。私钥未加密时可以为空。

如果仓库级已经配置同名 secrets，迁移到 `release` Environment 后删除仓库级副本，避免旧 workflow 继续读取。不要把私钥、密码、`.env` 或任何签名材料提交到仓库。工作流只在这些值需要用于签名的单个步骤中通过 `env` 注入；其他构建、测试、生成清单和发布步骤只使用公开配置或非敏感文件。

## 发布流程

1. 更新 `package.json`、`src-tauri/tauri.conf.json`、根 `Cargo.toml` 和 `src-tauri/Cargo.toml` 中的版本。
2. 提交并通过 PR 合并到 `main`，确认普通 CI 全部通过。
3. 在 `main` 包含该发布 commit 后创建并推送 `vX.Y.Z` tag。不要给未合并或未审批的 commit 打发布 tag。
4. 等待 `release` Environment 审批。审批通过后，工作流会重新构建未签名的 Windows 安装包，在独立步骤中签名，校验签名，再生成更新清单和校验清单。
5. `publish` job 校验 SHA-256 和 `latest.json` 后创建 GitHub Release。

Tauri 在本地生成 `Moss 启动器_X.Y.Z_x64-setup.exe`。工作流在签名前将安装包改名为 `Moss_X.Y.Z_x64-setup.exe`，使签名中的文件名、校验清单和下载地址保持一致。

发布 Release 必须包含：

- `Moss_X.Y.Z_x64-setup.exe`
- `Moss_X.Y.Z_x64-setup.exe.sig`
- `latest.json`
- `launcher-cli.exe`
- `mossbridge-server.exe`
- `SHA256SUMS.txt`

`SHA256SUMS.txt` 在安装包、`.sig`、`latest.json` 和两个 CLI 都生成之后才创建，并且不包含自身。

## 手动触发

`workflow_dispatch` 在不选择 tag、直接从分支触发时只执行检查并上传未签名的 Windows artifact，名称为 `windows-unsigned-<run_id>-<run_attempt>`。该 artifact 包含安装包和两个 CLI、`UNSIGNED_BUILD.txt`，不包含 `.sig` 或 `latest.json`，不能用于自动更新，也不会创建 Release。

如果从 tag ref 手动触发，仍会执行与 tag push 相同的版本、`main` 祖先和审批检查。

## 本地发行演练

在 Windows x64 上，从仓库根目录使用 PowerShell 7.3 或更高版本。首次构建需要联网获取依赖。请使用未设置正式签名密钥的终端。

```powershell
pnpm install --frozen-lockfile
cargo test --workspace --locked
cargo build --release --locked -p launcher-cli -p mossbridge-server
pnpm tauri build --no-bundle -- --locked
pnpm tauri bundle --no-sign --bundles nsis
pwsh -NoProfile -NonInteractive -File tools/release/test-update.ps1
```

[演练脚本](../tools/release/test-update.ps1)复制安装包和两个 CLI 到临时目录，生成一次性密钥，对安装包副本签名，再调用与正式发布共用的[清单生成脚本](../tools/release/write-manifest.ps1)。脚本复算五个文件的 SHA-256，检查顺序，并验证清单生成器会拒绝多余文件。演练结束后清理临时目录。本地产出的原始安装包仍未签名。

[更新器集成测试](../src-tauri/tests/release_update.rs)在无窗口的 Tauri 测试环境中模拟旧版本，通过回环地址检查更新、下载并验签，验证同版本不提示更新，篡改文件或版本号会失败。仅测试进程使用临时公钥和本机 HTTP 地址。测试不执行安装程序，也不修改正式配置。

## Windows 安装验收

分支手动构建和版本标签构建都会在打包后运行[安装测试](../tools/release/test-install.ps1)和更新演练。安装测试仅允许在 GitHub 托管的临时 Windows 运行器执行。发现已有安装、用户数据或启动器进程时会中止。

1. 用 NSIS 静默安装到含空格和中文的独立目录，核对安装路径、版本、卸载器和注册信息。
2. [比较程序摘要](../tools/release/verify-install.mjs)，在内存中处理 Tauri 的 NSIS 标识差异，保留构建文件原样。
3. 在临时运行器的应用数据目录写入标记，重复安装，验证标记仍在且未自动打开启动器。

首次验收应查看分支手动构建的日志和未签名产物。托管运行器可以验证干净的应用安装环境，不能覆盖缺少 WebView2 的消费版 Windows、用户已有实例迁移和真实游戏启动。正式版本还需从旧版客户端访问公开更新源，核对签名、安装后的版本、重启及实例保留情况。

## 签名与清单校验

当前安装的 Tauri CLI `2.13.0` 没有 `tauri signer verify` 子命令。工作流使用同一 CLI 的 `tauri signer sign --app-version X.Y.Z` 生成 Tauri updater `.sig`，然后把 Tauri 的 base64 包装解码为 minisign 文件，并用 `src-tauri/tauri.conf.json` 中的公钥执行：

```powershell
minisign -V -m Moss_X.Y.Z_x64-setup.exe -x installer.minisig -p updater.pub
```

minisign verifier 固定为 `2.0.1`，下载后先校验仓库中固定的 SHA-256，再执行。签名可信注释还必须包含正确的文件名和 `version:X.Y.Z`；任一校验失败都会阻止 `latest.json` 生成、artifact 上传和 GitHub Release 创建。

`latest.json` 在签名校验之后生成并再次校验：

- `version` 等于 `package.json` 和 `src-tauri/tauri.conf.json` 的版本。
- `platforms["windows-x86_64"].url` 精确等于当前 tag 的 GitHub Release 安装包 URL。
- `platforms["windows-x86_64"].signature` 精确等于 `.sig` 文件内容。
- 安装包与 `.sig` 均存在且非空。
- `src-tauri/tauri.conf.json` 的 `plugins.updater.requireSignedVersion` 为 `true`；签名可信注释必须绑定当前版本，更新器会拒绝缺失版本或版本不匹配的签名。

发布工作流只验证 updater 签名和发布产物完整性，不替代 Windows Authenticode 代码签名。

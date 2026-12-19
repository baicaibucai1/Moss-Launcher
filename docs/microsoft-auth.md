# 微软登录

Moss 启动器使用标准 OAuth 2.0 设备码流程，不内置任何第三方启动器的 client ID，也不使用 client secret。

## Azure 应用

1. 在 Microsoft Entra 管理中心创建“应用注册”。
2. 支持账户类型选择“个人 Microsoft 账户”（Minecraft Java 使用微软个人账户）。
3. 平台选择“移动和桌面应用程序”。
4. 在“身份验证”中启用“允许公共客户端流”（Allow public client flows）。
5. 不需要创建客户端密码。
6. 记录应用（客户端）ID。该 ID 是公开信息，但不能借用其他启动器的应用身份。

Minecraft Services 对新应用有独立准入要求。若账号链路已成功、但 `login_with_xbox` 或游戏所有权检查返回 403，先确认应用是否符合 [Minecraft 应用注册说明](https://aka.ms/AppRegInfo) 和 Minecraft Usage Guidelines，而不是调整代码绕过。

## 配置

运行时可设置：

```powershell
$env:MOSSBRIDGE_MS_CLIENT_ID = "00000000-0000-0000-0000-000000000000"
```

也可以在构建时传入同名环境变量，让安装版默认包含公开 client ID：

```powershell
$env:MOSSBRIDGE_MS_CLIENT_ID = "00000000-0000-0000-0000-000000000000"
pnpm tauri build
```

安装版的“设置 → 游戏账户 → Azure 应用 ID”也可以填写该公开 ID。它会随登录和启动请求传给后端，不需要重新编译；留空时回退到环境变量或构建内置值。

CLI 还支持显式参数：

```powershell
target\debug\launcher-cli.exe auth login --client-id <azure-app-id>
```

## 登录链路

```text
Microsoft device code
  → Microsoft OAuth token
  → Xbox Live user authenticate
  → XSTS authorize (RETAIL)
  → Minecraft Services login_with_xbox
  → entitlements/mcstore
  → minecraft/profile
```

实现位置：`crates/launcher-core/src/auth.rs`。登录完成后只保存 refresh token 与公开档案到 Windows Credential Manager；访问 token 只留在内存中，不写配置文件、不写日志。

## CLI 验证

```powershell
target\debug\launcher-cli.exe auth status
target\debug\launcher-cli.exe auth login
target\debug\launcher-cli.exe auth refresh
target\debug\launcher-cli.exe launch --version neoforge-21.1.268 --root .minecraft-test --online --server play.example.com:25565
target\debug\launcher-cli.exe auth logout
```

`auth status` 只显示玩家名与 UUID，不显示令牌。`launch --online` 会先刷新账号，再以 `user_type=msa`、Minecraft access token、XUID 和 client ID 生成启动参数。

浏览器打开设备码登录页并输入一次性代码后，CLI 应输出玩家名与 UUID；关闭并重新运行 `auth refresh`，应能在没有再次打开浏览器的情况下拿到新档案。Windows 凭据管理器中的目标名为 `com.mossbridge.launcher/microsoft-account`。

## 当前限制

- 没有 Azure client ID 时，界面按钮会显示“当前构建未配置 Azure client ID”，不会静默回退到伪造的在线身份。
- 目前只保存一个微软账户。
- 刷新失败不会清空已保存账号，但启动会被阻止；可重新登录或主动退出账号后使用离线模式。
- 登录阶段尚未提供可取消的后台任务；关闭设备码提示窗不会中断后台轮询。

# Mossbridge Login Bridge

Mossbridge 的 NeoForge 1.21.1 服务端登录桥接 mod。

它从 Minecraft 登录阶段的 `ServerboundHelloPacket.profileId` 读取客户端生成的 UUID v8 设备证明，调用服务器本地 CLI 的 `/v1/session/verify`，验证成功后把登录 GameProfile 替换成服务器账户的稳定 UUID。普通 UUID 按游客处理，不再被误判为证明。该 mod 不复制第三方启动器代码，也不内置任何账号或密钥。

## 前置条件

- Minecraft 1.21.1 + NeoForge 21.1.x
- 服务端 `online-mode=false`
- 服务端 CLI 已启动，并能从 Minecraft 进程访问
- 客户端由 Mossbridge 启动，或使用相同账户证明逻辑启动
- `managed` 模式必须配置 CLI `--access-key`；不部署桥接时，离线服务端不会执行托管账户限制

## 构建

```powershell
$env:JAVA_HOME = "C:\path\to\jdk-21"
.\gradlew.bat build
```

产物：`build/libs/mossbridge_bridge-1.0.0.jar`。把它放进 NeoForge 服务端的 `mods/` 目录。

## 启动参数

在服务端 JVM 参数中设置 CLI 地址：

```text
-Dmossbridge.cli.url=http://127.0.0.1:35384
```

默认验证失败会拒绝登录。调试时可以设置 `-Dmossbridge.fail-open=true` 回退到原版离线 UUID，但这会绕过托管账户验证，不建议用于正式服务器。

## 验证流程

1. 客户端登录携带 128 位设备证明，证明由设备令牌派生，不把令牌放进命令行。
2. 服务端桥接 POST 到 CLI 的 `/v1/session/verify`，提交 `playerName` 与 `deviceProof`。
3. CLI 校验证明、账户名和服务器模式，返回稳定 UUID 与规范化游戏名。
4. 桥接在创建离线资料之前完成校验。校验通过后使用服务器返回的稳定身份进入验证阶段，拒绝时直接断开。首次启用桥接时，旧世界中的玩家 UUID 不会自动迁移，需要按服务器数据策略处理。
5. 桥接目前只注入 UUID 和游戏名。原版客户端会拒绝未签名的服务器皮肤属性，因此账户皮肤只在启动器预览，游戏内同步尚未实现。

## 隔离联调验收

2026-12-18 在 Minecraft 1.21.1、NeoForge 21.1.268、Java 21 的独立世界完成验证。测试服务仅监听回环地址，使用 managed 模式。无界面测试客户端通过临时 HTTPS 代理注册后，检查登录响应中的玩家 UUID 与账户返回值相同，并从服务端日志确认进入世界。断开连接后停用该账户，复测确认服务端拒绝了登录。

验证时要比对 UUID。只检查模组被加载或客户端收到登录成功包，会漏掉旧版在原版登录流程开始后才替换身份的竞态。

## 限制

- 只支持 NeoForge 1.21.1 的离线模式服务端登录流程。
- 使用 HTTP CLI 时，本机或内网部署即可；公网应使用 HTTPS 反向代理。
- 客户端证明是长期有效的 128 位 bearer proof，登录链路本身没有加密；抓包者可以重放。它适合受信任的朋友私服，不是强认证；不要在不可信网络上裸跑。

# 服务器接入联调

## 测试边界

2026-12-18 使用独立的 NeoForge 21.1.268、Minecraft 1.21.1、Java 21 和临时世界完成联调。测试进程只监听回环地址。启动器界面、HTTPS 请求和游戏登录分别验证，未启动图形客户端。生产世界、线上账户库和公网 TLS 配置保持原状。

## 复测步骤

1. 创建新的临时目录，运行 `mossbridge-server init --server 127.0.0.1:41683 --dir project`。在 `project/mossbridge.json` 中把 `accountMode` 设为 `managed`，`loaderKind` 设为 `neoforge`，`loaderVersion` 设为 `21.1.268`。将一个无敏感内容的客户端配置放入 `project/client/config/`，执行 `mossbridge-server publish --dir project`。
2. 为临时服务单独生成访问密钥，通过服务进程环境传入 `MOSSBRIDGE_ACCESS_KEY`。以同一系统用户运行 `mossbridge-server serve --dir project` 和 `mossbridge-server menu --dir project`。检查菜单的 3、4、5 项。托管模式的诊断进程也需要该环境变量。
3. 在回环地址建立临时 HTTPS 反向代理，转发到 `127.0.0.1:41684`。证书名称应匹配测试主机，仅在测试进程内信任它。以下示例以测试代理监听 4443 为例，不需要向系统证书库导入证书。

```sh
curl --fail --cacert ./test-ca.pem https://127.0.0.1:4443/v2/server
curl --fail --cacert ./test-ca.pem https://127.0.0.1:4443/manifest.json
curl --fail --cacert ./test-ca.pem https://127.0.0.1:4443/v1/accounts/config
```

4. 检查 serverId 与项目配置一致，清单文件能通过代理下载且 SHA-256 一致。通过菜单创建一次性邀请。使用临时玩家注册，确认邀请状态变成 used。不要把邀请码、换绑码或设备凭据写入日志。
5. 在独立游戏目录按[登录桥说明](../server-bridge/README.md)部署桥接 JAR，设置 `server-ip=127.0.0.1`、`server-port=41683`、`online-mode=false`，并传入 JVM 参数 `-Dmossbridge.cli.url=http://127.0.0.1:41684`。不要复用已有世界。
6. 通过游戏登录流程确认返回的 UUID 与注册时一致，并检查服务器记录的进服事件。退出后通过菜单停用该账户，下一次登录应被拒绝。结束后关闭临时进程并清理临时数据。

## 上线前还需要验证

以受控域名和公开可信的证书配置 HTTPS。检查游戏端口加一对应的清单，或在 HTTPS 默认端口提供 `/.well-known/mossbridge.json`。同一服务来源需要能访问账户 API 和清单文件。用桌面启动器从空实例完成一次自动发现、注册、同步和进服。公网 HTTP 健康检查不能代替这个流程。

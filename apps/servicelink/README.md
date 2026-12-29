# Moss ServiceLink 界面预览

本目录是新的管理客户端前端原型。继续使用仓库中的 React、Vite、Moss 标识和桥梁插画。独立于 `apps/service` 的旧版安装程序与 Tauri 命令，未注册任何真实管理操作。

## 离线预览

从仓库根目录运行以下命令即可生成 `target/servicelink-preview/ServiceLink.html`。不需要运行开发服务器，打包命令不会打开窗口。

```powershell
pnpm exec tsc -p apps/servicelink --noEmit
pnpm exec vite build apps/servicelink --config apps/servicelink/vite.config.ts
node apps/servicelink/tests/pack.mjs
```

离线单文件内嵌插画，Vite 会给出大分块提醒。离线产物明确禁用外部网络请求。沿用旧面板无界面测试所需的 Playwright 环境，运行 `node apps/servicelink/tests/smoke.mjs`。可通过 `MOSS_TEST_CHROMIUM` 指向本机 Chromium headless shell。设置 `LINK_SHOTS` 为已存在的输出目录可保存浅色概览和深色历史截图。

## 交互与限制

- 首次打开显示带有合成历史记录的示例连接。右上角「模拟数据」可切换到仅监控、服务异常、拒绝、撤权或主机身份不符。切换后需手动申请，正常场景由本地定时器模拟独立审批。单次会话最多 5 分钟。
- 切换主机或实例时结束旧连接。新连接从一次采样开始。可点概览指标查看对应历史，或在偏好设置调整采样频率。记录只保留在当前页面内存中。横轴按采样序号等距排列，标签为对应样本的本机时间。
- 事件控制台显示脱敏类型和级别。暂停只冻结显示。任务中心将虚构计划和离线记录分开。不能提交、执行或审批。
- [演示数据](src/preview.ts) 与 [采样和事件组件](src/Readings.tsx) 已分开。`PreviewSource` 仅抽象模拟采样，当前没有原生通信层。未来接入 [P2T](../../tools/mossctl/README.md#ssh-read) 时需要移除模拟授权，原生端独立核验主机与管理服务身份，保管设备密钥、处理挑战、等待服主核准和串行请求。界面仅接收授权范围、有效期和经过筛选的结果。
- 真实客户端应以服务端授权为准，处理空结果、不可达和缺失指标。不能用演示数据填补真实状态，不能把读取时刻当成事件发生时间。旧连接结果不得更新新的目标。P2T 只允许状态和脱敏事件，更新与审批需走独立协议。

## 查看一条演练摘要

在「任务中心」粘贴服主在本机导出的 `mossctl auth drill status <任务编号> --json` 紧凑单行输出，点击「查看记录」。无需连接。输入只在本页处理，切换页面、主机、实例或会话状态会清除记录。只收 [P2C](../../tools/mossctl/README.md#local-drill) 的单条演练摘要，不能粘贴计划、凭据或原始日志。

[查看器](src/DrillStatus.tsx) 校验字段、时序、演练标记和结果。它无法确认来源和当前有效性，不把实例同名视作身份匹配。导出时的审计告警会保留。自动化默认使用内建样例，设置 `LINK_DRILL_SAMPLE` 可选用隔离环境生成的已完成演练摘要文件。只使用合成数据，截图会显示任务编号和实例标识。

## 只读样例

侧栏「只读样例」直接引用 [两份合成观测](../../crates/servicelink-core/examples/observations.json)。隔离联调页展示管理通道可用但游戏不可达的情况，零值测试页保留在线人数、探测延迟与内存的真实零值。空缺指标不回填模拟数据，事件只展示类别和级别。此页面不会创建连接、修改授权或查阅真实日志。复现见 [核心联调说明](../../crates/servicelink-core/README.md)。

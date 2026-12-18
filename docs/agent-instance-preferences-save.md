# 前端任务：避免实例设置部分保存时误报全部失败

在 Mossbridge 工作区处理 React / TypeScript 前端。保留当前未提交改动，只用后台命令行和隔离的无头浏览器，不启动桌面程序、不重启或终止进程、不触碰真实用户数据、不提交或推送。Rust 隔离切换由另一位 agent 负责。

## 已复现

在临时浏览器上下文打开本地 Web 预览，打开「实例管理」，选择手动 6144 MB，并从标准隔离改为完全隔离。仅在该测试上下文让 Storage.prototype.setItem 对以 mossbridge-instance-preferences: 开头的键抛出 QuotaExceededError，然后保存。页面显示「无法保存实例设置」，取消并重开后却发现隔离已变成完全隔离、内存仍跟随全局。此复现使用模拟实例，不涉及真实目录。桌面端接口接通后也会经过同一保存逻辑。

## 目标

1. 查看 src/hooks/useLauncherState.ts 的 saveInstancePreferences、src/lib/instancePreferences.ts、src/components/InstanceSettingsDialog.tsx 和 src/api.ts 的 updateInstanceIsolation。当前代码先提交隔离，再写 localStorage。将两个设置的成功、失败和重试状态区分清楚，未改变的部分不要重复写入。仅改内存或偏好时不要调用隔离命令，仅改隔离时不应因浏览器存储故障误报失败。
2. 优先保证偏好写入失败时不会提前改变隔离。若预写偏好后隔离命令被拒绝，应恢复原偏好。若存在无法回滚的部分成功、响应丢失或刷新失败，应重新读取实际状态，明确告诉用户哪部分已成功、哪部分需重试，保留未保存草稿。禁止用静默反向切换目录补偿。保存过程中锁定当前实例，避免重复提交。不要修改全局设置或其他实例。
3. 保持接口 update_instance_isolation({ instanceId, expectedIsolation, isolation }) 和 GameInstance.isolationOptions 不变。检查 Web 预览的更新逻辑，避免原地修改 React 持有的 demoInstances 对象。
4. 使用隔离测试覆盖单独修改、同时修改、写入失败、删除偏好失败、后端拒绝、仅刷新失败、取消、重试及重载。验证失败时的提示与重新打开后的实际状态一致。保留正常的恢复全局、零音量及实例间隔离。
5. 跑 pnpm build、git diff --check、cargo fmt --all -- --check、cargo test --workspace --locked --offline --quiet、cargo clippy --workspace --all-targets --locked --offline -- -D warnings。汇报修改文件与验证结果。

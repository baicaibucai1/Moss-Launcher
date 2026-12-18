# 给 DeepSeek 的任务：支持当前实例切换隔离模式

在 Mossbridge 工作区完成 Rust / Tauri 后端。保留工作树现有改动，只用后台命令行，不启动 GUI、不结束游戏或启动器、不使用真实用户目录测试、不提交、不推送。React 弹窗、按实例保存的内存和游戏偏好、启动请求以及隔离接口调用已接好，无需重做 UI。

## 接口

- 先查看 src/api.ts 的 GameInstance、updateInstanceIsolation 和 src/hooks/useLauncherState.ts 的 saveInstancePreferences。
- 在 src-tauri/src/instances.rs 的 InstanceView 增加 isolation_options，序列化为 isolationOptions。每次 list、active_view、switch、create 及更新返回值都应按实例状态计算可选目标。仅当支持切换时返回目标，例如当前为 modded 可返回 ["full"]。没有可切换目标时返回 []。
- 在 src-tauri/src/commands.rs 新增 update_instance_isolation，在 src-tauri/src/lib.rs 注册。前端传入 { instanceId, expectedIsolation, isolation }，后两者取值 shared、modded、full。成功返回更新后的 InstanceView，失败返回可直接展示的中文原因。

## 操作语义

1. 与其他实例写操作共用 BusyGuard 和实例管理器写锁。写入时再次确认是当前实例、原模式与 expectedIsolation 相同、实例清单可写、没有运行中的游戏或任务、未请求退出。拒绝失效请求，不依赖前端选项进行权限判断。
2. 先支持非默认独立实例 modded 和 full 互换。保持 game_root 不变，按 runtime_root_for 选择共享运行库或实例 .runtime。保留旧目录及已校验缓存，绝不删除或覆盖存档、配置、模组。默认实例必须维持 shared。涉及 shared 的转换会改变游戏根目录，本轮不提供静默迁移，也不让多个实例混用存档。
3. 复用实例清单的原子写入、校验、索引持久化和失败回滚机制，保留其他字段及中断安装标记。按新运行目录重新判断可启动性，缺文件时让现有安装 / 修复流程补齐。若遇到目录重解析点、未完成事务或损坏清单，按项目现有安全检查拒绝危险操作。
4. 仅使用临时目录添加回归测试，覆盖两种方向、重载持久化、存档与旧资源保留、默认或共享实例拒绝、活动实例变化、旧状态不符、忙碌、写入失败回滚、运行库缺失和中断安装。检查前端无需改动即可启用隔离选项。

## 验收命令

- cargo test --workspace --locked --offline --quiet
- cargo clippy --workspace --all-targets --locked --offline -- -D warnings
- cargo fmt --all -- --check
- pnpm build
- git diff --check

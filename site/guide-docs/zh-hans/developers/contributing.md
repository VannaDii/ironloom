# 贡献

开发和完整工作区验证使用 Debian 上的 Rust 与 GNU/Linux。Alpine 仍是生产容器目标，需要单独进行打包和目标平台检查；GNU 测试通过不代表 Alpine 执行已通过验证。不要修改固定版本的 SDK 或关闭功能来使 Alpine 开发构建通过。macOS 编译与命令执行需要各自适用的检查；这些检查均不授权模型初始化或推理。

`rust-toolchain.toml` 与 Docker 构建器均使用受支持的 Rust `1.96` 发布系列，允许补丁更新，而不固定某个编译器补丁版本。验证候选版本时运行 `rustup update 1.96` 并记录 `rustc --version`。Dependabot 每周检查 Cargo、运行时基础镜像、文档包和 GitHub Actions；未经明确恢复授权，托管工作流继续保持禁用。相关编译器、镜像和库更新应一同审查，运行现有适用检查并提交经过测试的锁文件。升级到较新的受支持编译器时，同时更新 Rust 发布系列和 Docker 构建器。SDK 的精确修订及其限定范围的策略例外，在替代依赖图经过审查前保持不变；更新提议或编译成功本身并不代表后端已通过验证。

发布变更前请运行 Rust 和文档验证关卡。

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo deny check
cargo audit
npm run docs:build
```

公共契约位于其所属 crate 附近，并由 `crates/*/schemas` 下已提交的模式文件表示。

在公共契约变更后，从 Rust 契约类型生成模式文件：

```sh
cargo run -p ironloom-schemas
```

验证已提交的模式文件没有漂移：

```sh
cargo run -p ironloom-schemas -- --check
```

## 文档开发

使用以下命令运行 VitePress 开发服务器：

```sh
npm run docs:dev
```

使用以下命令构建静态站点：

```sh
npm run docs:build
```

当功能变更影响已记录的表面时，请在同一个变更中更新英文源文档和所有本地化文档。

## 打包的 Metal 元数据辅助程序

macOS 构建使用目标 Swift 和 SDK 编译 `metal.swift`，架构及部署目标与 Cargo/rustc 一致。缺少目标工具时构建失败。准确的字节内嵌后，由存储在现有私有状态根目录下原子发布并验证。被修改的字节、符号链接及不安全权限均被拒绝；无需操作员提供清单或选择路径。Linux 不调用 Swift。

`embedded-mistral` 仅在 macOS 启用固定版本 SDK 的 Metal 编译功能。适配器支持显式选择 CPU，以及在编译了此功能的 macOS 构建中显式选择 Metal 设备；不会自动选择后端或回退到 CPU。构建和提取不观测设备、不初始化模型、不运行推理，也不代表硬件已通过验证。

SDK 的 Metal 功能还需要 Xcode Metal Toolchain 编译器组件；Swift 元数据辅助程序本身不需要此组件。缺少 Metal 编译器会导致构建失败，不允许因此禁用着色器编译或回退到 CPU。

`just mac-build` 构建要发布的 Mac 服务，其中包含本地引擎。启动时，`ironloom serve` 会打印构建中包含的引擎，或打印 `this build has no local engine`。这一行只说明构建内容，不表示存在 GPU 或可以加载模型。Linux 镜像不含本地引擎。

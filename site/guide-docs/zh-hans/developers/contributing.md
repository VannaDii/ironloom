# 贡献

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

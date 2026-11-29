# 快速开始

先配置选定的 PostgreSQL 和 OpenFGA，再显式初始化全新架构后启动服务。现有安装不会自动重置或升级。使用安装令牌注册首位操作者，再通过已认证 API 配置项目、凭据和团队。

Discord 控制、线程绑定、本地设置表单和静态应用生成已移除。没有 `/setup` 路由，也不会回退到加密设置文件。缺少必需的基础设施配置时拒绝启动。

```sh
cargo run -p ironloom-runtime --bin ironloom -- initialize
cargo run -p ironloom-runtime --bin ironloom -- serve
```

[Configuration](../api/configuration.md) · [HTTP API](../api/runtime-http.md)

完整命令执行、资源准入、最终检查和交付仍未完成。脚本测试不代表原生平台或真实推理已通过验证。

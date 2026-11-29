# 简介

Ironloom 是通过网页操作界面和原生远程主机适配器执行授权工程流程的 Rust 服务。GitHub 仍是真实来源，SonarCloud 提供质量检查。传输适配器不拥有业务规则。

Discord 控制、线程绑定、本地设置表单和静态应用生成已移除。没有 `/setup` 路由，也不会回退到加密设置文件。缺少必需的基础设施配置时拒绝启动。

[HTTP API](api/runtime-http.md) · [Architecture](developers/architecture.md)

完整命令执行、资源准入、最终检查和交付仍未完成。脚本测试不代表原生平台或真实推理已通过验证。

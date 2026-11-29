---
layout: home
title: Ironloom
titleTemplate: false
hero:
  name: Ironloom
  text: 可审计的工程运营。
  tagline: 通过网页和原生控制执行授权工程。
  image:
    src: /ironloom-mark.svg
    alt: Ironloom 标志
  actions:
    - theme: brand
      text: 开始设置
      link: /zh-hans/guides/getting-started
    - theme: alt
      text: 阅读 API 文档
      link: /zh-hans/api/
---

<div class="ironloom-home">
  <section class="ironloom-section">
    <div>
      <h2>通过已认证会话操作。</h2>
    </div>
    <div>
      <p>Ironloom 是通过网页操作界面和原生远程主机适配器执行授权工程流程的 Rust 服务。GitHub 仍是真实来源，SonarCloud 提供质量检查。传输适配器不拥有业务规则。</p>
      <div class="ironloom-list">
        <a href="/zh-hans/guides/operator-workflows">操作员工作流</a>
        <a href="/zh-hans/developers/architecture">运行时架构</a>
      </div>
    </div>
  </section>

  <section class="ironloom-section">
    <div>
      <h2>显式初始化，保留当前状态。</h2>
    </div>
    <div>
      <p>先配置选定的 PostgreSQL 和 OpenFGA，再显式初始化全新架构后启动服务。现有安装不会自动重置或升级。使用安装令牌注册首位操作者，再通过已认证 API 配置项目、凭据和团队。</p>
      <div class="ironloom-list">
        <a href="/zh-hans/guides/setup">初始设置</a>
        <a href="/zh-hans/guides/deployment">k3s 部署</a>
      </div>
    </div>
  </section>

  <section class="ironloom-section">
    <div>
      <h2>同时面向人类和语言模型的文档。</h2>
    </div>
    <div>
      <p>该站点提供指南、开发者文档、API 参考页面、站点地图元数据、JSON-LD 结构化数据，以及适合 LLM 读取的输出。</p>
      <div class="ironloom-list">
        <a href="/zh-hans/developers/contributing">开发者文档</a>
        <a href="/llms.txt">LLM 索引</a>
      </div>
    </div>
  </section>
</div>

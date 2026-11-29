---
layout: home
title: Ironloom
titleTemplate: false
hero:
  name: Ironloom
  text: Auditable engineering operations.
  tagline: Authorized engineering through web and native control.
  image:
    src: /ironloom-mark.svg
    alt: Ironloom mark
  actions:
    - theme: brand
      text: Start setup
      link: /guides/getting-started
    - theme: alt
      text: Read API docs
      link: /api/
---

<div class="ironloom-home">
  <section class="ironloom-section">
    <div>
      <h2>Operate through authenticated conversations.</h2>
    </div>
    <div>
      <p>Ironloom is a Rust service for authorized engineering workflows through the web operator and native remote-host adapters. GitHub remains the source of truth; SonarCloud supplies quality checks. Transport adapters do not own business rules.</p>
      <div class="ironloom-list">
        <a href="/guides/operator-workflows">Operator workflows</a>
        <a href="/developers/architecture">Runtime architecture</a>
      </div>
    </div>
  </section>

  <section class="ironloom-section">
    <div>
      <h2>Initialize explicitly. Preserve current state.</h2>
    </div>
    <div>
      <p>Configure the selected PostgreSQL and OpenFGA services, then run explicit fresh initialization before serving. Existing installations are never reset or upgraded automatically. Register the first operator with the installer token, then configure projects, credentials and the editable team through authenticated factory APIs.</p>
      <div class="ironloom-list">
        <a href="/guides/setup">Initial setup</a>
        <a href="/guides/deployment">k3s deployment</a>
      </div>
    </div>
  </section>

  <section class="ironloom-section">
    <div>
      <h2>Documented for humans and language models.</h2>
    </div>
    <div>
      <p>The site ships guides, developer documentation, API reference pages, sitemap metadata, JSON-LD structured data, and LLM-readable outputs.</p>
      <div class="ironloom-list">
        <a href="/developers/contributing">Developer docs</a>
        <a href="/llms.txt">LLM index</a>
      </div>
    </div>
  </section>
</div>

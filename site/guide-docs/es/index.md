---
layout: home
title: Ironloom
titleTemplate: false
hero:
  name: Ironloom
  text: Operaciones de ingeniería auditables.
  tagline: Ingeniería autorizada mediante web y control nativo.
  image:
    src: /ironloom-mark.svg
    alt: Marca de Ironloom
  actions:
    - theme: brand
      text: Empezar configuración
      link: /es/guides/getting-started
    - theme: alt
      text: Leer docs de API
      link: /es/api/
---

<div class="ironloom-home">
  <section class="ironloom-section">
    <div>
      <h2>Opere mediante conversaciones autenticadas.</h2>
    </div>
    <div>
      <p>Ironloom es un servicio Rust para flujos de ingeniería autorizados mediante el operador web y adaptadores nativos de host remoto. GitHub sigue siendo la fuente de verdad; SonarCloud aporta controles de calidad. Los transportes no contienen reglas de negocio.</p>
      <div class="ironloom-list">
        <a href="/es/guides/operator-workflows">Flujos de operación</a>
        <a href="/es/developers/architecture">Arquitectura del runtime</a>
      </div>
    </div>
  </section>

  <section class="ironloom-section">
    <div>
      <h2>Inicialice explícitamente. Conserve el estado actual.</h2>
    </div>
    <div>
      <p>Configure PostgreSQL y OpenFGA y ejecute la inicialización explícita de un esquema nuevo antes de servir. Las instalaciones existentes nunca se borran ni actualizan automáticamente. Registre al primer operador con el token de instalación y configure proyectos, credenciales y equipo mediante las API autenticadas.</p>
      <div class="ironloom-list">
        <a href="/es/guides/setup">Configuración inicial</a>
        <a href="/es/guides/deployment">Despliegue en k3s</a>
      </div>
    </div>
  </section>

  <section class="ironloom-section">
    <div>
      <h2>Documentado para personas y modelos de lenguaje.</h2>
    </div>
    <div>
      <p>El sitio publica guías, documentación para desarrollo, páginas de referencia de API, metadatos de sitemap, datos estructurados JSON-LD y salidas legibles por LLM.</p>
      <div class="ironloom-list">
        <a href="/es/developers/contributing">Docs para desarrollo</a>
        <a href="/llms.txt">Índice LLM</a>
      </div>
    </div>
  </section>
</div>

# API de crates

Ironloom mantiene estrictas las responsabilidades de cada crate para que la orquestación del runtime permanezca separada de la lógica de dominio.

| Crate | Responsabilidad |
| --- | --- |
| `ironloom-core` | IDs tipados, primitivas de repositorio y rama, errores compartidos. |
| `ironloom-service` | Contratos validados del servicio, autenticación y registro nativo, y puertos independientes de la composición. |
| `ironloom-config` | Infraestructura y configuración editable de la fábrica; consultas externas explícitas. |
| `ironloom-artifacts` | Envoltorios de artefactos inmutables y contratos de esquema. |
| `ironloom-storage` | Registros duraderos, cifrado privado, dependencias administradas e índices por elemento de trabajo. |
| `ironloom-policy` | Decisiones de política que fallan de forma cerrada. |
| `ironloom-process-graph` | Validación y enrutamiento del process graph tipado. |
| `ironloom-queue` | Contratos duraderos del ciclo de vida de work items. |
| `ironloom-observability` | Registros de auditoría y telemetría. |
| `ironloom-worktrees` | Seguridad de worktrees locales de git. |
| `ironloom-gates` | Política de validación y contratos de resultados de los controles. El runtime gestiona la ejecución física mediante el límite de procesos de los trabajadores. |
| `ironloom-workers` | Envoltorios de solicitud/respuesta y registro de workers en proceso. |
| `ironloom-supervisor` | Reglas puras de roles configurados y despacho de workers. |
| `ironloom-github` | Solicitudes API de GitHub como fuente de verdad, transporte HTTP y proyecciones de repositorio, pull request y check-runs. |
| `ironloom-sonarcloud` | Bootstrap de SonarCloud, transporte HTTP, polling de quality gate y normalización de issues. |
| `ironloom-runtime` | Composición autenticada, HTTP/SSE y vida útil de adaptadores. |

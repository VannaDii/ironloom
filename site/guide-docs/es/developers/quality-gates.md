# Controles de calidad

Ironloom conserva validación estricta mediante formateo de Cargo, Clippy, pruebas, política de dependencias, auditoría de vulnerabilidades, esquemas, build de documentación, build de Docker, render de Helm y análisis de SonarCloud.

## Controles locales

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
just test
cargo run -p ironloom-schemas -- --check
cargo deny check
cargo audit
just scripts-test
npm run docs:build
helm lint deploy/helm/ironloom
helm template ironloom deploy/helm/ironloom
```

## Atajos de recetas

- `just external-probe` usa credenciales reales enlazadas al runtime para leer el estado de repositorio fuente de verdad en GitHub y consultar el estado de calidad e incidencias de SonarCloud.
- `just gates` ejecuta los controles locales comunes de formato, Clippy, pruebas, esquemas, comportamiento del script bootstrap de SonarCloud, docs, Helm, política de dependencias y auditoría de vulnerabilidades. En todos los sistemas necesita Docker, porque las pruebas de scripts inician contenedores reales.
- `just test` ejecuta las pruebas de Rust con todas las funciones. En Linux inicia PostgreSQL y OpenFGA para la ejecución y los elimina al terminar, por lo que necesita Docker y ejecutar `scripts/linux-test-setup.sh` una vez. En un Mac, las pruebas que necesitan estos servicios se omiten por ahora, y la salida las cuenta.
- `just test-linux` ejecuta las pruebas con todas las funciones en una pequeña máquina virtual Ubuntu 24.04 mediante Lima, como usuario normal y en un cgroup delegado.
- Los títulos de los pull requests deben seguir Conventional Commits, porque el título se convierte en el commit de `main`. `scripts/check-commit-messages.sh` lo comprueba en CI.

## Controles de publicación

- Docker Buildx construye `docker/ironloom-runtime/Dockerfile`.
- Helm publica `deploy/helm/ironloom` como chart OCI.
- GitHub Pages publica el sitio público VitePress.
- SonarCloud recibe cobertura Rust LCOV desde `cargo llvm-cov` y un informe JSON de Clippy generado por el mismo comando de lint que exige CI.
- SonarCloud analiza los archivos del sitio de documentación, pero los excluye del cálculo de cobertura para que Rust LCOV siga siendo la señal del quality gate.
- Después del análisis de SonarCloud, CI espera la tarea del motor de cómputo del scanner e imprime el estado del quality gate y cada condición del análisis que subió esta ejecución. Un pull request se juzga con su propio quality gate y un push a una rama con el gate de esa rama; un análisis anterior o el resultado de otra rama nunca cuentan.
- CI verifica el proyecto SonarCloud `vannadii_ironloom` antes del análisis, lo crea cuando SonarCloud devuelve 404 y alinea la rama principal de SonarCloud con la rama predeterminada de GitHub. Si ya existe una rama no principal obsoleta con el nombre de destino, CI la elimina antes de renombrar la rama principal de SonarCloud y verifica el resultado.
- Un pull request falla cuando SonarCloud no tiene un resultado de quality gate para él. Un push a una rama cuyo gate es `NONE` se juzga con el gate predeterminado de la organización, usando las medidas del mismo análisis. Los valores ausentes o ilegibles, las comparaciones desconocidas y las condiciones incumplidas hacen fallar la ejecución.
- El probe externo del runtime usa el mismo fallback al gate predeterminado de la organización cuando SonarCloud devuelve `NONE`, por lo que los probes en vivo informan passed o failed en lugar de dejar el quality gate pendiente.
- El secreto `SONAR_TOKEN` debe poder crear/leer el proyecto, gestionar la rama principal, enviar análisis, leer el quality gate, leer los quality gates de la organización y leer las medidas del proyecto; no necesita permiso para modificar quality gates.

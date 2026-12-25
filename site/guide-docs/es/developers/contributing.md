# Contribuir

Usa GNU/Linux con Rust en Debian para el desarrollo y la validación de todo el espacio de trabajo. Alpine sigue siendo el destino del contenedor de producción y necesita sus propias comprobaciones de empaquetado y del destino; superar las pruebas en GNU no califica la ejecución en Alpine. No modifiques el SDK fijado ni desactives funciones para conseguir que compile un entorno de desarrollo Alpine. La compilación y la ejecución de comandos en macOS requieren sus comprobaciones aplicables; ninguna de estas comprobaciones autoriza inicializar modelos ni ejecutar inferencia.

Rust sigue la serie compatible `1.96` tanto en `rust-toolchain.toml` como en el constructor Docker, permitiendo actualizaciones de parche sin fijar un único parche del compilador. Ejecuta `rustup update 1.96` y registra `rustc --version` al validar un candidato. Dependabot revisa semanalmente Cargo, las imágenes base, los paquetes de documentación y GitHub Actions; mantén desactivados los flujos alojados hasta su restauración explícita. Revisa juntos los cambios relacionados del compilador, las imágenes y las bibliotecas, ejecuta los controles existentes pertinentes y conserva los archivos de bloqueo probados. Actualiza juntos la serie de Rust y el constructor Docker al pasar a un compilador compatible más reciente. Las revisiones exactas del SDK y sus excepciones de política limitadas no cambian hasta revisar el nuevo conjunto de dependencias; una propuesta de actualización o una compilación correcta no califican por sí solas un backend.

Ejecuta los controles de validación de Rust y documentación antes de publicar cambios.

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo deny check
cargo audit
npm run docs:build
```

Los contratos públicos viven cerca de sus crates propietarios y se representan con archivos de esquema comprometidos bajo `crates/*/schemas`.

Genera archivos de esquema desde los tipos de contrato Rust después de cambios en contratos públicos:

```sh
cargo run -p ironloom-schemas
```

Verifica que los archivos de esquema comprometidos no tengan drift:

```sh
cargo run -p ironloom-schemas -- --check
```

## Desarrollo de documentación

Ejecuta el servidor de desarrollo de VitePress con:

```sh
npm run docs:dev
```

Construye el sitio estático con:

```sh
npm run docs:build
```

Cuando un cambio de funcionalidad afecte una superficie documentada, actualiza los documentos fuente en inglés y todos los documentos localizados dentro del mismo cambio.

## Auxiliar de metadatos Metal incluido

macOS compila `metal.swift` con Swift y el SDK del destino, respetando la arquitectura y el destino de despliegue de Cargo/rustc. La ausencia de herramientas hace fallar la compilación. Los bytes exactos se incluyen y almacenamiento los publica y verifica de forma atómica bajo la raíz privada existente. Se rechazan cambios, enlaces simbólicos y permisos inseguros; no se requiere manifiesto ni ruta del operador. Linux no invoca Swift.

`embedded-mistral` habilita la función de compilación Metal del SDK fijado solo en macOS. El adaptador admite CPU explícita y dispositivos Metal seleccionados explícitamente en compilaciones de macOS con esa función, sin selección automática del backend ni alternativa CPU. Compilar y extraer no observa dispositivos, inicializa modelos ni ejecuta inferencia, y no cualifica hardware.

La función Metal del SDK también requiere el compilador Xcode Metal Toolchain; el auxiliar Swift por sí solo no lo requiere. Su ausencia hace fallar la compilación y no autoriza desactivar los shaders ni recurrir a CPU.

`just mac-build` compila el servicio de Mac que se distribuye, con el motor local incluido. Al iniciar, `ironloom serve` muestra qué motores están incluidos, o `this build has no local engine`. La línea describe solo la compilación: no indica que haya una GPU ni que se pueda cargar un modelo. La imagen de Linux no tiene motor local.

# Configuración inicial

Configure PostgreSQL y OpenFGA y ejecute la inicialización explícita de un esquema nuevo antes de servir. Las instalaciones existentes nunca se borran ni actualizan automáticamente. Registre al primer operador con el token de instalación y configure proyectos, credenciales y equipo mediante las API autenticadas.

Se retiran el control de Discord, los enlaces de hilos, el formulario local y la generación de aplicaciones estáticas. No existe la ruta `/setup` ni una alternativa mediante archivo de configuración cifrado. Faltas de infraestructura obligatoria impiden el arranque.

```sh
cargo run -p ironloom-runtime --bin ironloom -- initialize
cargo run -p ironloom-runtime --bin ironloom -- serve
```

[Configuration](../api/configuration.md) · [HTTP API](../api/runtime-http.md)

La ejecución completa de comandos, la admisión de recursos, los controles finales y la entrega siguen pendientes. Las pruebas simuladas no califican plataformas nativas ni inferencia real.

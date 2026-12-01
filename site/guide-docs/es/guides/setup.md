# Configuración inicial

Configure PostgreSQL y OpenFGA y ejecute la inicialización explícita de un esquema nuevo antes de servir. Las instalaciones existentes nunca se borran ni actualizan automáticamente. Registre al primer operador con el token de instalación y configure proyectos, credenciales y equipo mediante las API autenticadas.

Se retiran el control de Discord, los enlaces de hilos, el formulario local y la generación de aplicaciones estáticas. No existe la ruta `/setup` ni una alternativa mediante archivo de configuración cifrado. Faltas de infraestructura obligatoria impiden el arranque.

```sh
cargo run -p ironloom-runtime --bin ironloom -- initialize
cargo run -p ironloom-runtime --bin ironloom -- serve
```

[Configuration](../api/configuration.md) · [HTTP API](../api/runtime-http.md)

La ejecución completa de comandos, la admisión de recursos, los controles finales y la entrega siguen pendientes. Las pruebas simuladas no califican plataformas nativas ni inferencia real.

Guardar las opciones de lecciones y entrega no completa por sí solo la configuración. La aplicación mantiene Configuración como página inicial mientras falten roles habilitados o sus opciones obligatorias de modelo y ubicación. Con las opciones completas se abre Proyectos aunque el espacio de trabajo, el aislamiento de comandos o la infraestructura del nodo no estén disponibles temporalmente; esos bloqueos se muestran por separado. Todas las páginas siguen accesibles mediante navegación manual.

Los administradores autenticados pueden registrar el nodo configurado del servicio receptor desde Acceso y conexiones o mediante `POST /api/v1/nodes`, con un ID de comando explícito, ID de nodo, ID físico de host aprovisionado, clave pública, referencia de acceso a la clave protegida y revisión del protocolo. El servicio fija la instalación y el operador aprobador según la autoridad actual; rechaza otro nodo, reemplazos conflictivos, la ausencia de CSRF o del permiso EnrollNode. Un comando idéntico reproduce su recibo exacto. El registro y su notificación se confirman juntos antes de crear el primer proyecto. El formulario no genera claves, demuestra su posesión ni registra un host remoto arbitrario.

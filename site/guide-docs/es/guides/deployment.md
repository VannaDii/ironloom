# Despliegue

El chart incluye servicios fijados de PostgreSQL 18 y OpenFGA. PostgreSQL usa roles y bases separados para Ironloom y OpenFGA; base de datos, estado, proyectos y modelos tienen volúmenes persistentes distintos. Para una base externa, configure `postgresql.enabled=false` y `database.existingSecret` / `database.urlKey`. Para OpenFGA externo, use `openfga.enabled=false`, `openfga.url` explícito y un secreto de token opcional. Un fallo de conexión no selecciona otra instalación. El inicio nativo de dependencias sigue pendiente.

En una instalación Helm nueva, `initialization.enabled=true` crea trabajos de inicialización de una sola ejecución. Ironloom rechaza un esquema existente; el inicializador OpenFGA exige una base de aplicación vacía antes de ejecutar su inicializador oficial. Las actualizaciones y los reinicios no ejecutan estos trabajos. Para una instalación ya inicializada, configure `initialization.enabled=false` y abra sus mismos datos persistentes. Nunca borre datos ni volúmenes para conseguir inicializar. El arranque inicial conserva al único administrador autenticado.

```mermaid
flowchart LR
  DB[(Fresh PostgreSQL)] --> Init[ironloom initialize]
  Init --> Service[ironloom serve]
  FGA[Configured OpenFGA] --> Service
  Service --> Account[Register and authenticate]
  Account --> Bootstrap[One-time bootstrap]
  Bootstrap --> Ready[Recover same-user initial grants]
```

La imagen compila el cliente Flutter web fijado y lo sirve desde `/usr/share/ironloom/operator`. `runtime.operatorAssetsRoot` establece `IRONLOOM_OPERATOR_ASSETS_ROOT`; omita esta variable para ofrecer solo la API. El directorio absoluto y el índice deben existir y ser legibles; el inicio no los crea. La navegación respeta `runtime.publicUrl`, su prefijo y ambas formas de la raíz con o sin barra final. GET/HEAD admiten MIME y rangos de bytes sin caché; archivos ausentes y rutas API desconocidas devuelven 404. La navegación SPA devuelve el índice. La contención canónica rechaza escapes por rutas o enlaces simbólicos. El servicio funciona sin root, capacidades añadidas ni escritura en la raíz; esto no valida espacios de nombres de comandos, GPU, Mac ni inscripción real del relay nativo.

Proporcione `IRONLOOM_CONFIG_KEY` mediante el secreto de configuración: base64 de 32 bytes. El token inicial se consume al establecer el administrador autenticado; no es una contraseña reutilizable. El registro de cuentas usa la ruta de autenticación. Configure `runtime.publicUrl` con su ruta base y límites positivos explícitos `download.maxFileBytes` / `download.maxTransferBytes`.

Renderizar el chart no despliega ni valida inferencia. Mantenga separados los directorios persistentes y sus propietarios. No borre PVC ni reinicie datos para eludir fallos de conexión o autenticación.


El servicio monta configuración, instrucciones, conversaciones y SSE bajo la ruta pública. SSE requiere `Last-Event-ID`; el desbordamiento emite `ironloom.error` y exige resincronización. Desconectar el transporte no cancela la ejecución. Configure `IRONLOOM_NODE_ID` estable y las rutas absolutas separadas `IRONLOOM_PROJECTS_ROOT` / `IRONLOOM_MODELS_ROOT`; Helm proporciona almacenamiento persistente separado. El registro de adaptadores, el aislamiento y la ejecución completa siguen en desarrollo.


El aislamiento de comandos Linux usa un proceso auxiliar, espacios de nombres de bubblewrap, rutas de escritura explícitas y seccomp. Los fallos de aislamiento impiden ejecutar el comando. Las pruebas nativas cubren aislamiento, enlaces simbólicos y limpieza de descendientes. El contenedor incluye bubblewrap/Git con UID/GID 1000. El flujo completo, la validación de ejecución Alpine y el trabajo Mac/GPU siguen pendientes.


Las reservas de ejecución vinculan el nodo, la instancia exacta del servicio y un contador de propiedad monotónico. Una reserva caducada no se renueva ni se reintenta automáticamente; los procesos o cambios externos sin resolver impiden la recuperación explícita. El proceso auxiliar protege la terminación del padre desde el inicio. Las pruebas nativas pasan; la política Docker de este host impide crear espacios de nombres, por lo que los trabajadores del contenedor no se ejecutan. El flujo completo sigue en desarrollo.

Los permisos de Linux distinguen archivos exactos `write_files` y subárboles `write_directories`. Crear, editar, eliminar y mover archivos exactos usa herramientas nativas; los comandos reciben solo montajes explícitos de directorios. Los árboles escribibles rechazan enlaces duros y seccomp bloquea enlaces nuevos. La propiedad persistente de rutas permanece hasta confirmar la detención o conciliación, incluso tras vencer el arrendamiento. La integración completa de la pasarela sigue en curso.

La admisión Linux requiere supervisión externa y un subárbol cgroup v2 delegado con escritura limitada. El ejemplo nativo es `deploy/systemd/ironloom.service`: configure juntos `IRONLOOM_COMMAND_SYSTEMD_UNIT` literal e `IRONLOOM_COMMAND_CGROUP_ROOT` absoluto. El servicio debe verificar unidad/MainPID/pertenencia reales, delegación, parada de toda la unidad, SIGKILL final y plazo finito antes de validar el ejecutor. Si falta o no coincide, los comandos quedan inhabilitados y administración/configuración siguen disponibles. Una ruta escribible o un cgroup vacío no validan por sí solos la limpieza al morir el propietario. Detener la unidad incluye Ironloom y sus comandos, no PostgreSQL/OpenFGA separados; cancelar un comando afecta solo a su subgrupo.

Los valores Docker/Helm predeterminados no proporcionan delegación cgroup escribible ni validan este ciclo de vida. La vía de contenedores aún necesita un contrato init/runtime compatible para muerte del propietario y solo su propio subárbol delegado; no use modo privilegiado, `CAP_SYS_ADMIN` ni cgroups del host con escritura global. La VM Linux de Docker Desktop forma parte de ese límite. Alpine sigue siendo el destino de producción; desarrollo y validación completa usan Debian/GNU.

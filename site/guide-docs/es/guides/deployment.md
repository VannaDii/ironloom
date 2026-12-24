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

Los servicios y trabajadores Linux se despliegan en contenedores, incluido k3s; no se requiere un nodo Linux nativo. macOS nativo admite varios trabajadores locales y trabajadores remotos opcionales. Los clientes web y de escritorio se conectan a los servicios en contenedores.

Los comandos Linux mantienen bubblewrap, espacios de nombres, rutas escribibles ligadas a descriptores y seccomp interno, con un cgroup v2 delegado creado por operación. El propietario del contenedor debe limpiar al morir el servicio, incluso antes de incorporar el auxiliar. La cancelación ordinaria afecta solo a su operación. Los valores Docker/Helm predeterminados y cgroups de solo lectura no validan esta vía. La delegación, los permisos y la muerte del propietario aún requieren implementación y pruebas reales; un nombre RuntimeClass o una ruta escribible no bastan. No use contenedores privilegiados, `CAP_SYS_ADMIN` ni escritura global de cgroups del host. El inicio exige Tini estándar como PID 1 supervisando directamente Ironloom en el espacio PID privado validado, una vista cgroup privada y un montaje cgroup v2 propiedad del servicio. Solo entonces crea la base fija `/sys/fs/cgroup/commands`, seleccionada con `IRONLOOM_COMMAND_CGROUP_ROOT`; no crea rutas antecesoras arbitrarias. El runtime debe terminar el contenedor cuando sale su proceso principal. Esta comprobación local no valida físicamente la limpieza al morir el propietario. La recuperación conserva el espacio, identidad de servicio, raíz y ámbito originales; un espacio nuevo, un arrendamiento vencido o un Pod ausente no demuestran que el contenedor anterior terminó.

Los permisos de Linux distinguen archivos exactos `write_files` y subárboles `write_directories`. Crear, editar, eliminar y mover archivos exactos usa herramientas nativas; los comandos reciben solo montajes explícitos de directorios. Los árboles escribibles rechazan enlaces duros y seccomp bloquea enlaces nuevos. La propiedad persistente de rutas permanece hasta confirmar la detención o conciliación, incluso tras vencer el arrendamiento. La integración completa de la pasarela sigue en curso.

Mac usa Seatbelt y la limpieza de mejor esfuerzo aceptada. Limpiar el auxiliar, grupo y descendientes conocidos y unir la salida puede liberar las rutas de esa operación; los descendientes omitidos o escapados y la muerte del supervisor siguen siendo limitaciones explícitas. Resultado, limpieza y autoridad actual son independientes. La caducidad no demuestra limpieza ni permite repetición automática. La administración y configuración siguen disponibles sin infraestructura de comandos compatible.

Alpine sigue siendo el destino de producción. Desarrollo y validación completa usan Debian/GNU; los controles de plataforma no sustituyen la validación real del despliegue.

La propuesta k3s está en `deploy/k3s/`. El overlay Helm define `runtime.runtimeClassName`, `runtime.hostUsers`, `runtime.securityContext` y `runtime.commandCgroupRoot` solo para el Deployment runtime; no cambia bases de datos, autorización ni inicializadores. Los valores predeterminados permanecen iguales. Instale únicamente un handler y nodo validados explícitamente; la propuesta por sí sola no valida ejecución.

## Hosts con Ubuntu 24.04 o posterior

Ubuntu impide de forma predeterminada que bubblewrap cree un espacio de nombres de usuario, por lo que los comandos Linux no pueden iniciarse. Cargue el perfil incluido con Ironloom. Permite que `/usr/bin/bwrap` cree espacios de nombres de usuario; los demás programas siguen bloqueados cuando se inician directamente. Aun así, cualquier usuario local puede obtener un espacio de nombres de usuario si ejecuta un programa a través de bubblewrap.

```sh
sudo install -m 0644 deploy/apparmor/ironloom-bwrap /etc/apparmor.d/ironloom-bwrap
sudo apparmor_parser -r /etc/apparmor.d/ironloom-bwrap
```

Si no se puede cargar el perfil, la alternativa es `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`. Desactiva esta protección de Ubuntu en toda la máquina: cualquier programa de cualquier usuario podrá crear un espacio de nombres de usuario. Es preferible usar el perfil.

# API HTTP del servicio

El servicio autenticado utiliza Tokio/Axum y la ruta base configurada. `ironloom serve` abre la instalación PostgreSQL existente. `ironloom initialize` crea explícitamente un esquema nuevo y el estado del token inicial; rechaza un esquema existente. Los errores y reinicios nunca crean datos de reemplazo.

El acceso al servicio es independiente de las credenciales del proveedor. El inicio de sesión devuelve `AuthenticatedSession`, establece la cookie HttpOnly `ironloom_session` y entrega la prueba CSRF en `ironloom_csrf` y la cabecera `x-ironloom-csrf`. Las mutaciones requieren esa cabecera. Las cookies respetan la ruta base, SameSite=Lax y Secure con HTTPS. Se rechazan solicitudes de otros orígenes. OIDC requiere además una cookie de flujo de un solo uso vinculada al navegador.

| Method | Path | Contract / transport |
| --- | --- | --- |
| POST | `/api/v1/auth/register` | `LoginRequest`; initial `x-ironloom-setup-token`, later current administrator + CSRF |
| POST | `/api/v1/auth/local` | `LoginRequest` → `AuthenticatedSession` + cookies |
| GET | `/api/v1/auth/session` | Current `AuthenticatedSession`; no-store |
| POST | `/api/v1/auth/oidc/start` | `OidcStart` → authorization URL JSON + HttpOnly flow cookie |
| POST | `/api/v1/auth/oidc/callback` | `OidcCallback` → `AuthenticatedSession` + cookies |
| POST | `/api/v1/auth/bootstrap` | `BootstrapRedeem` → fixed `BootstrapState`; CSRF |
| POST | `/api/v1/auth/logout` | Revoke current session and clear cookies; CSRF |
| GET | `/healthz` | Process liveness, root path |
| GET | `/readyz` | Selected PostgreSQL and OpenFGA binding reachable; separate from execution setup, root path |

Configuración obligatoria: `IRONLOOM_DATABASE_URL`, `IRONLOOM_OPENFGA_URL`, `IRONLOOM_CONFIG_KEY` (base64, 32 bytes), `IRONLOOM_PUBLIC_URL` y ambos límites de descarga. Solo la inicialización explícita lee `IRONLOOM_INSTALLER_TOKEN`. Son opcionales `IRONLOOM_OPENFGA_TOKEN` e `IRONLOOM_OIDC_CONNECTIONS`, un arreglo JSON con `{id, issuer, client_id, client_secret, redirects}` y URL de retorno exactas permitidas. El correo electrónico no determina la identidad.

La ejecución de roles, los adaptadores y los recursos del operador siguen en implementación. Estas rutas de autenticación están implementadas; no constituyen una fábrica completa.


La paginación del historial requiere una dirección explícita, permite filtrar por turno y conserva el orden cronológico dentro de cada página en la secuencia de eventos solicitada. La búsqueda de conversaciones requiere `order=created_at` para clientes nativos u `order=human_interaction` para el panel. Las ubicaciones locales vacías, desactivadas o sin intersección impiden la ejecución. Las rutas HTTP de configuración, instrucciones e historial usan el servicio autenticado compartido; la composición completa sigue en desarrollo.


El servicio monta configuración, instrucciones, conversaciones y SSE bajo la ruta pública. SSE requiere `Last-Event-ID`; el desbordamiento emite `ironloom.error` y exige resincronización. Desconectar el transporte no cancela la ejecución. Configure `IRONLOOM_NODE_ID` estable y las rutas absolutas separadas `IRONLOOM_PROJECTS_ROOT` / `IRONLOOM_MODELS_ROOT`; Helm proporciona almacenamiento persistente separado. El registro de adaptadores, el aislamiento y la ejecución completa siguen en desarrollo.


El aislamiento de comandos Linux usa un proceso auxiliar, espacios de nombres de bubblewrap, rutas de escritura explícitas y seccomp. Los fallos de aislamiento impiden ejecutar el comando. Las pruebas nativas cubren aislamiento, enlaces simbólicos y limpieza de descendientes. El contenedor incluye bubblewrap/Git con UID/GID 1000. El flujo completo, la validación de ejecución Alpine y el trabajo Mac/GPU siguen pendientes.


Las reservas de ejecución vinculan el nodo, la instancia exacta del servicio y un contador de propiedad monotónico. Una reserva caducada no se renueva ni se reintenta automáticamente; los procesos o cambios externos sin resolver impiden la recuperación explícita. El proceso auxiliar protege la terminación del padre desde el inicio. Las pruebas nativas pasan; la política Docker de este host impide crear espacios de nombres, por lo que los trabajadores del contenedor no se ejecutan. El flujo completo sigue en desarrollo.


Las lecturas y los comandos HTTP para editar, cambiar ámbito o eliminar lecciones verifican permisos actuales de gestión y uso compartido sin exigir acceso al origen. La eliminación borra el contenido y conserva solo identidad sin contenido para reintentos autorizados. La recuperación usa el estado actual, sin restaurar visibilidad anterior. La ejecución de flujos sigue en desarrollo.

`GET /api/v1/projects?limit=100` devuelve metadatos con autorización vigente, ordenados por interacción humana y con cursor opaco `after`. Los montajes no disponibles y los nodos propietarios remotos permanecen visibles con `storage: unavailable`; leer el catálogo nunca crea directorios sustitutos. Se comprueba Git sin ejecutar hooks ni inferencia. La creación de proyectos y el aprovisionamiento de fuentes siguen en desarrollo.

`POST /api/v1/commands` admite cambios persistentes de presupuesto además de gestionar lecciones. Los límites se pueden editar o desactivar independientemente de la aprobación del plan. Los contadores contables y el uso desconocido son de solo lectura; no se permite cambiar moneda con exposición pendiente. El cambio aceptado guarda atómicamente el evento y recibo del actor; repetirlo no crea otro evento. Los demás comandos de ejecución siguen en desarrollo.

La entrada humana, la orientación del turno y los controles de asignación usan la ruta persistente de comandos. Una entrada nueva guarda atómicamente su historial original, turno, asignación, instrucciones copiadas y cola del nodo propietario. La repetición conserva el resultado original antes de comprobar el turno mutable. La coordinación usa el rol de orquestación habilitado o el gestor de producto estándar, sin otra opción de entrada ni requisito global de preparación.

Las instantáneas exponen `pause_requested` anulable: ausente sin asignación activa, falso sin pausa pendiente y verdadero mientras se espera un límite seguro. Confirmar pausa o terminación exige registros persistentes de solicitudes, procesos, mutaciones y rutas sin actividad pendiente. El vencimiento del arrendamiento, el fin del flujo y aceptar cancelación no prueban terminación. Las confirmaciones en segundo plano conservan el orden de interacción humana.

`GET /api/v1/assignments/{id}/instructions` devuelve copias autorizadas y revisiones aplicadas/confirmadas aunque el espacio de trabajo no esté disponible. Editar plantillas conserva la elección explícita sobre copias activas. La inferencia de roles, preguntas/aprobaciones, herramientas, árboles de trabajo e integración final siguen en desarrollo.

La configuración añade `endpoints` (proveedor, base API, dialecto y facturación explícitos, soporte de streaming, herramientas, uso y niveles de razonamiento) y `source_accounts` (host y elección explícita entre acceso anónimo o referencia de credencial). Ambos usan `/api/v1/configuration`, heredan por ámbito y sustituyen solo la lista enviada; una lista vacía la borra. Las URL rechazan credenciales incrustadas, consultas, fragmentos y HTTP remoto sin cifrar. Un endpoint ausente, facturación incompatible o esfuerzo no admitido bloquea la disponibilidad del perfil remoto sin probar inferencia. Las descargas conservan su selección de cuenta en privado; la integración de callbacks sigue en curso.

Cambiar el destino efectivo de una credencial requiere `ReplaceCredential`, incluidos los perfiles de proyectos heredados afectados por un cambio global. La ejecución normal comprueba `UseCredential`; el permiso de uso no permite redirigir un secreto compartido a otra URL de proveedor o a otro host de origen.

Los perfiles locales guardan `local_binding`: `inventory_id` inmutable, archivos relativos `weights` exactos, `tokenizer`/`template` opcionales y `options: EngineLoadOptions`. Sin enlace no hay disponibilidad; no se elige el primer archivo ni un modelo, motor o dispositivo alternativo. `ModelFilesQuery` selecciona un inventario o un host/repositorio/revisión completos, con páginas limitadas. El endpoint autenticado `GET /api/v1/models/files` consulta metadatos de revisiones exactas o inventario verificado; los metadatos por sí solos no verifican una instalación y devuelve rutas, tamaños opcionales, SHA-256 y procedencia, nunca URL de transferencia. Los pesos de archivos Kaggle se eligen del inventario extraído.

El orden y los resultados de los turnos se guardan en sus cursores de eventos reales. El almacenamiento permite ambas direcciones, anclas inversas inclusivas y lectura acotada de ID de elementos en orden persistido; rechaza anclas ajenas, ausentes o futuras. La relación de asignación/proyecto se publica antes de devolver entrada o repetición, conservando la recuperación si falla. La disponibilidad con clave API admite respuestas sin streaming; las cuentas elegibles siguen requiriéndolo. La integración de callbacks nativos está pendiente.


`GET /api/v1/credentials` devuelve metadatos opacos de las credenciales que el operador autenticado puede ver, usar o gestionar actualmente. `POST /api/v1/credentials` acepta `CredentialCommand` para crear credenciales privadas, reemplazarlas, compartir o revocar permisos y eliminarlas, con CSRF, repetición segura del comando y control de revisión. Los permisos de uso, reemplazo, compartir y eliminación son independientes; permitir ver no permite usar. El secreto se cifra con la identidad inmutable del propietario y recurso; nunca aparece en respuestas de lectura, auditorías ni contexto de trabajadores. Al eliminarlo se borra el secreto y se conserva una marca de identidad. Los permisos pendientes se recuperan desde los metadatos actuales bloqueados; un reintento antiguo no restaura permisos revocados.

Los callbacks de control nativo conservan la sesión de servicio existente de la persona que importa y comprueban que siga vigente y no revocada. La importación acepta el registro protegido actual de ChatGPT (`auth_mode: chatgpt`, `tokens.access_token`, `refresh_token`, `id_token`, `account_id` y `oauth_provenance.issuer`/`client_id`); rechaza claves API y otros modos. Los tokens de cuenta y relay permanecen cifrados y separados de las credenciales de inferencia. Activar, desactivar, reemplazar o eliminar incrementa la generación de autenticación, de modo que un callback antiguo no puede restaurar una conexión retirada. La eliminación conserva la generación como marca de borrado. La composición del transporte sigue en curso; estos callbacks no demuestran una inscripción activa ni validación de plataforma.

La renovación OAuth conserva el valor exacto de `Retry-After` en HTTP 429 y comunica los HTTP 5xx transitorios como indisponibilidad. Los permisos inválidos y HTTP 401/403 siguen siendo fallos de autenticación; ningún fallo reemplaza la cuenta almacenada.

HTTP 503 con `Retry-After` también conserva esa demora exacta; los demás HTTP 5xx transitorios siguen indicando indisponibilidad.

El inicio nativo comprueba modelo, proveedor y esfuerzo dentro de la misma transacción duradera del comando de proyecto. Una conversación vacía no tiene rol seleccionado y rechaza sustituciones no vacías. La reconexión conserva el primer comando de la persona, clave de solicitud y huella del contenido; revisiones posteriores no lo reconstruyen. Cada repetición comprueba permisos y sesión actuales. La finalización exige el evento terminal exacto y su posición en el historial: un texto parcial fallido no se completa y cada resultado de herramienta debe coincidir con la llamada original y su éxito o fallo registrado.

Los callbacks del relay y de las vistas nativas usan la misma sesión de servicio vinculada y el bloqueo transaccional de la generación actual de inscripción. Las secuencias, confirmaciones de fragmentos, cursores de suscripción y posiciones de vista sobreviven al reinicio; los cursores del relay son distintos de los puntos de lectura de eventos del servicio. La entrega vuelve a comprobar los permisos actuales. Si se deniega una vista, se retira su cola de transporte sin cancelar trabajo, borrar el historial ni bloquear otros flujos. Los identificadores de solicitudes y las actualizaciones CAS hacen idempotentes los reintentos. Desconectar una vista no completa ni detiene una tarea. Estas pruebas deterministas no validan un relay activo, el cliente nativo, macOS ni inferencia real.


Las llamadas de fuentes usan la sesión actual, el proyecto, la cuenta de fuente explícita y la revisión de credenciales. Cada solicitud vuelve a comprobar el acceso y solo permite credenciales para el host HTTPS oficial seleccionado. Sustituir o eliminar una credencial, cambiar su vínculo o cerrar la sesión invalida la llamada capturada; un fallo de acceso configurado nunca cambia a acceso anónimo.

GET `/api/v1/models/files` devuelve metadatos paginados sin secretos de una revisión exacta o instalación verificada. La continuación vincula proyecto, cuenta actual, revisiones de credenciales y configuración, selector, tamaño de página y lista completa; se rechazan páginas obsoletas. El acceso se comprueba de nuevo tras consultar la fuente. Hugging Face verifica el commit devuelto, ModelScope exige su identificador completo y Kaggle una versión numérica exacta. Las licencias desconocidas siguen siendo desconocidas. Kaggle solo ofrece archivos después de extraerlos y verificarlos. Las rutas son relativas a la instalación exacta. El operador elige pesos, tokenizador y plantilla individuales; se conservan las opciones explícitas de contexto, concurrencia, borrador, caché y aceleradores. Cambiar el inventario borra las selecciones anteriores; el acceso no disponible o revocado impide guardar el vínculo.


El límite de respuesta guarda la identidad original de inferencia, trabajador y turno antes de contactar al proveedor; vuelve a comprobar rol, perfil, instrucciones copiadas y permisos actuales, y consume la salida sin depender del visor ni de quien espera. Los datos acumulados de uso se sustituyen, no se suman. Fallos, eventos ajenos o fin de conexión conservan la propiedad incierta; cancelar no confirma la detención. Preguntas y planes solo liberan ejecución inactiva. Respuestas y aprobaciones conservan turno y revisión exactos; el servicio calcula el hash del alcance, supuestos, criterios, perfiles y permisos. Revisar el plan elimina la aprobación anterior; repetir un comando aceptado no aprueba la revisión nueva. Responder en pausa no reanuda el trabajo. Editar el presupuesto no requiere revisar ni aprobar de nuevo el plan. La planificación completa de roles y herramientas y la composición final siguen en curso.

# API de configuración

La configuración de runtime se resuelve dando prioridad a los valores del entorno sobre los valores de configuración cifrados.

## Entorno de configuración

| Variable | Requerida | Descripción |
| --- | --- | --- |
| `IRONLOOM_CONFIG_KEY` | Sí | Material de clave de 32 bytes codificado en Base64. Se requiere antes de mostrar entradas de configuración. |
| `IRONLOOM_INSTALLER_TOKEN` | Sí | Token generado por el operador y requerido para enviar cambios de configuración. |
| `IRONLOOM_STATE_ROOT` | Sí | Raíz de estado para datos `.ironloom` y almacenamiento de configuración cifrada. |

## Entorno de runtime

| Variable | Requerida para readiness | Descripción |
| --- | --- | --- |
| `IRONLOOM_PUBLIC_URL` | Sí | URL pública del runtime. |
| `IRONLOOM_DISCORD_APPLICATION_ID` | Sí | ID de aplicación de Discord usado para la autorización del servidor. |
| `IRONLOOM_DISCORD_TOKEN` | Sí | Token de Discord o referencia de secreto. |
| `IRONLOOM_DISCORD_PUBLIC_KEY` | Sí | Clave pública de Discord o referencia de secreto. |
| `IRONLOOM_GITHUB_TOKEN` | Sí | Token de GitHub o referencia de secreto. |
| `IRONLOOM_SONARCLOUD_TOKEN` | Sí | Token de SonarCloud o referencia de secreto. |
| `IRONLOOM_SONARCLOUD_ORGANIZATION` | Sí | Organización de SonarCloud. |
| `IRONLOOM_SONARCLOUD_PROJECT_KEY` | Sí | Clave de proyecto de SonarCloud. |
| `IRONLOOM_OPENAI_API_KEY` | Se requiere un método de OpenAI | Clave API de OpenAI. |
| `IRONLOOM_OPENAI_OAUTH_SESSION` | Se requiere un método de OpenAI | Referencia de sesión OAuth de OpenAI. |

## Orden de resolución

1. Variables de entorno.
2. Archivo de configuración cifrado en `${IRONLOOM_STATE_ROOT}/setup/config.enc.json`.
3. Error de campo de runtime faltante.

Los valores requeridos vacíos fallan de forma cerrada.


La imagen compila el cliente Flutter web fijado y lo sirve desde `/usr/share/ironloom/operator`. `runtime.operatorAssetsRoot` establece `IRONLOOM_OPERATOR_ASSETS_ROOT`; omita esta variable para ofrecer solo la API. El directorio absoluto y el índice deben existir y ser legibles; el inicio no los crea. La navegación respeta `runtime.publicUrl`, su prefijo y ambas formas de la raíz con o sin barra final. GET/HEAD admiten MIME y rangos de bytes sin caché; archivos ausentes y rutas API desconocidas devuelven 404. La navegación SPA devuelve el índice. La contención canónica rechaza escapes por rutas o enlaces simbólicos. El servicio funciona sin root, capacidades añadidas ni escritura en la raíz; esto no valida espacios de nombres de comandos, GPU, Mac ni inscripción real del relay nativo.

El analizador distingue URL externas explícitas de selección administrada; una URL vacía es inválida y no activa una alternativa local. Los servicios administrados requieren `IRONLOOM_STATE_ROOT` absoluto y una clave de cifrado; PostgreSQL administrado también exige `IRONLOOM_MANAGED_DATABASE_ROOT`. OpenFGA administrado con PostgreSQL externo requiere su `IRONLOOM_OPENFGA_DATABASE_URL` separado. `IRONLOOM_POSTGRES_BIN_DIR` e `IRONLOOM_OPENFGA_BIN` opcionales y absolutos seleccionan ejecutables instalados; no se descargan binarios. La inicialización totalmente externa no requiere directorio local, clave ni identidad de nodo. Los comandos del servicio usan este ciclo de vida seleccionado.

Los comandos `serve` e `initialize` gestionan ahora la duración de las dependencias seleccionadas. `Serve` exige estado administrado existente y nunca ejecuta `initdb` ni inicializa esquemas. Solo `Initialize` explícito sobre almacenamiento nuevo puede crear un clúster PostgreSQL e inicializar OpenFGA; el comando `initialize` crea después únicamente un esquema nuevo de Ironloom. La inicialización exclusiva de la base no selecciona ni inicia OpenFGA. Las credenciales cifradas y los archivos privados de bloqueo de propietario, control y consumidores persisten tras reiniciar; los bloqueos del sistema pertenecen al proceso actual y se liberan cuando termina. PostgreSQL administrado usa la versión 18 y, por defecto, roles y bases separados para la aplicación y OpenFGA; OpenFGA administrado usa la versión fijada 1.23.0 en la interfaz local. Un almacén externo de OpenFGA seleccionado explícitamente puede usar un esquema nuevo de propiedad separada: el inicializador comprueba ese espacio y rechaza esquemas de Ironloom, del sistema o no vacíos sin borrar otros datos. Un fallo externo nunca activa servicios administrados como alternativa. Los consumidores conectados nunca detienen al propietario; el cierre solo detiene hijos recién creados y exactamente identificados cuando no quedan otros consumidores locales o PostgreSQL observados, conservando procesos recuperados o inciertos. Estas pruebas deterministas no califican Mac, el enlace nativo ni la inferencia. El inicializador fijado acepta el selector explícito de URI PostgreSQL `options=-c search_path=<schema>`; los selectores no admitidos o ignorados se rechazan.

Para inicialización nativa completa, omita `IRONLOOM_DATABASE_URL` o seleccione explícitamente almacenamiento administrado de autorización con `IRONLOOM_OPENFGA_DATABASE_URL`. El inicializador exclusivo de una base externa conserva sus dos entradas: URL y token de instalación; no inicia OpenFGA. Antes de que `serve` abra estado administrado, las raíces privadas de estado y base deben estar separadas de proyectos y modelos escribibles, incluidos anidamientos y alias simbólicos existentes. El arranque no crea raíces de trabajo. Las tareas de transporte y las conexiones de base se cierran antes de detener dependencias administradas, incluso si falla el arranque. Reinicializar rechaza la instalación existente sin borrarla. La conexión de proveedores y motores, las herramientas completas y la entrega final siguen pendientes.

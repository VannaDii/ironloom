# API de almacenamiento

Solo `ironloom-storage` accede a rutas `.ironloom/`. Los artefactos conservan suma de verificación, elemento de trabajo y correlación, y se indexan por elemento; no se crea identidad ni índice de enlace de hilos. PostgreSQL conserva registros, sesiones, reintentos de comandos, historial y cercas. Las credenciales cifradas y las dependencias administradas permanecen separadas de proyectos y modelos escribibles. Retirar el lector no elimina archivos existentes.

Se retiran el control de Discord, los enlaces de hilos, el formulario local y la generación de aplicaciones estáticas. No existe la ruta `/setup` ni una alternativa mediante archivo de configuración cifrado. Faltas de infraestructura obligatoria impiden el arranque.

La ejecución completa de comandos, la admisión de recursos, los controles finales y la entrega siguen pendientes. Las pruebas simuladas no califican plataformas nativas ni inferencia real.

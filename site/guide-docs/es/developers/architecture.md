# Arquitectura

Runtime compone y ejecuta efectos; supervisor enruta; policy define autorización actual; storage persiste. Se conservan validación de grafos, despacho de workers, pruebas de comandos de validación con éxito, fallo y tiempo límite, y firma. Se elimina el puente Discord-a-validación.

Se retiran el control de Discord, los enlaces de hilos, el formulario local y la generación de aplicaciones estáticas. No existe la ruta `/setup` ni una alternativa mediante archivo de configuración cifrado. Faltas de infraestructura obligatoria impiden el arranque.

La ejecución completa de comandos, la admisión de recursos, los controles finales y la entrega siguen pendientes. Las pruebas simuladas no califican plataformas nativas ni inferencia real.

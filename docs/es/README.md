# Guía de Borg Agent en español

Borg Agent es un agente de programación local escrito en Grail sobre una base
nativa en C11. Incluye una interfaz de terminal, sesiones persistentes,
herramientas, varios proveedores de modelos y colaboración con subagentes.

## Instalación e inicio

Linux y macOS:

```sh
curl -fsSL https://borg.ml/install | sh
```

Windows PowerShell:

```powershell
irm https://borg.ml/install.ps1 | iex
```

## Primeros pasos

Ejecuta `borg` en el directorio de un proyecto y escribe una solicitud. Todo lo
demás ocurre dentro de la sesión: `/help` muestra los controles, **Ajustes ›
Proveedores** (o `/login`) conecta proveedores, `/model` cambia de modelo y
`/resume` retoma una sesión anterior. El acceso de Claude es propio de Borg,
separado del de Claude Code. La lista completa de proveedores está en el
[README en inglés](../../README.md#key-capabilities).

## Idioma de la interfaz

Elige español en **Ajustes › Apariencia › Idioma de la interfaz**, o escribe en
`agent.toml`:

```toml
ui_language = "es"
```

La preferencia se guarda en `~/.config/borg/v2/agent.toml`. El idioma de la
interfaz es independiente del idioma de respuesta: `ui_language` traduce los
elementos de Borg, mientras que **Ajustes › Agente › Idioma de respuesta**
(`response_language`) controla el idioma de las respuestas y borradores del
modelo. Los nombres de comandos, identificadores de modelos,
rutas, salidas originales de herramientas y contenido del usuario no se
traducen.

## Ciclo de vida de las sesiones

Todas las sesiones locales pertenecen al demonio `borgd`. Cerrar una terminal
solo desconecta esa vista; no detiene una solicitud activa ni los subagentes.
Otra interfaz puede conectarse a la misma sesión persistente. `borgd` no se
cierra cuando sus sesiones quedan inactivas.

La documentación normativa completa está disponible en inglés:

- [ciclo de vida de sesiones](../session-lifecycle.md)
- [personalización del agente](../customization.md)
- [README completo](../../README.md)

## Privacidad

Borg no tiene telemetría: ni analíticas, ni recuentos de uso, ni señales de
actividad, ni informes de fallos. Nunca envía tus mensajes, código, rutas ni
datos de sesión a ningún sitio que no hayas elegido. Solo se conecta a los
proveedores y buscadores que configuras, a Borg Remote si lo activas, a GitHub
para buscar actualizaciones y a metadatos públicos de modelos.

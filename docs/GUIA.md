# JUMP — Just Use My PC

Servidor **MCP de computer use para Windows**, escrito en Rust, enfocado en velocidad y **CodeMode**:
en lugar de decenas de herramientas atómicas, JUMP expone solo dos (`execute` y `help`). El modelo escribe
JavaScript que orquesta la API global `jump.*` dentro de un sandbox QuickJS: en una sola llamada puede
lanzar una app, esperar su ventana, teclear, hacer click, verificar con una captura y devolver texto +
imágenes. Menos turnos de inferencia, menos tokens de esquema y acciones locales en milisegundos.

## Estado (Fase 1 — MVP funcional)

- **Captura**: DXGI Desktop Duplication (caché de fotograma por monitor cuando no hay cambios, composición manual
  del cursor) con fallback automático a GDI `BitBlt`; JPEG (`jpeg-encoder` SIMD), reescalado SIMD
  (`fast_image_resize`), multi-monitor, regiones, 1280 px de ancho máximo por defecto (JPEG q78).
  `JUMP_CAPTURE=auto|dxgi|gdi` fuerza el backend (cada captura reporta `backend`).
- **Ratón**: `SendInput` (click izq/der/medio/x1/x2, doble/triple click, modificadores, move con duración,
  drag con pasos, wheel vertical/horizontal).
- **Teclado**: combos (`ctrl+shift+t`, `win+r`, `alt+f4`, `ctrl+plus`…), `keyDown/keyUp`, `type` por
  portapapeles (por defecto) o Unicode carácter a carácter. Layout-independiente para texto.
- **Ventanas y apps**: enumeración visible con orden Z, restauración y foco, lanzamiento por alias/exe/.lnk/URL/UWP
  (`launch(app, {waitForWindow})` lanza y espera en una sola operación), `waitForWindow`, `waitForWindowClosed`,
  `waitForFocus`, `waitForChange`/`mark`/`observe`, índice de apps del Menú Inicio (.lnk vía COM) + UWP/MSIX
  (`Get-StartApps`) + apps en ejecución, con alias EN/ES (`notepad` → «Bloc de notas»). El índice se cachea en
  disco (`%LOCALAPPDATA%\JUMP\apps-cache.json`, TTL 12 h) y se precalienta en segundo plano al arrancar el MCP.
- **UI Automation**: `jump.uia.tree/query/find` (texto, sin imagen) con árbol **deduplicado y sin chrome**
  (controles espejo de WinForms, botones Minimize/Maximize/Close, menú Sistema), filtros `role`, `name`, `value`,
  `equals`, `contains`, `enabled`, `focused`, `interactiveOnly`, `includeText`, `maxElements`; caché del último
  snapshot para que `click`/`setValue`/`invoke` por id no re-ecorran el árbol; helpers `uia.fill(label, value)`
  (etiqueta → campo más cercano), `uia.clickText(texto)` y `uia.find(...)`.
- **Esperas por condición**: `waitForElement`, `waitForValue` (string exacto, substring o RegExp; polling de
  60 ms), `waitForWindow`, `waitForWindowClosed`, `waitForFocus`, y `actAndVerify(action, {expect, retries?})`
  para ejecutar una acción y verificar su efecto (cambio visual, elemento, valor, ventana, cierre, foco).
- **Flujos guardados**: `jump.flows.save/list/run/read/remove` guardan recetas JS parametrizadas en
  `.jump/flows/<nombre>.js` (o `JUMP_FLOWS_DIR`) y las ejecutan en el mismo sandbox.
- **Estado**: monitores/DPI, cursor, ventana activa, idle, memoria, elevación, portapapeles, `wait`.
- **CodeMode**: QuickJS aislado (sin fs/red/procesos), timeout con interrupción, límite de memoria,
  máx. 8 capturas adjuntas por llamada, `console.*` capturado, errores con ubicación, `help()` dentro del script.
- **Eficiencia (menos turnos y tokens)**: un solo `execute` encadena todo el flujo (abrir → esperar →
  inspeccionar → llenar → enviar → verificar); capturas solo de la ventana o región de interés
  (`screenshot({window, region})`); UIA compacta con filtros y helpers; esperas por condición; flujos reutilizables.
- **MCP**: servidor stdio con `rmcp` (2 tools: `execute`, `help`), imágenes inline en el resultado.
- **Harness de pruebas**: `jump agent "<tarea>"` contra la API OpenAI-compatible de OpenCode, con imágenes
  dentro de mensajes `role:"tool"`, poda de capturas antiguas, `--reasoning <nivel>` (o `JUMP_AGENT_REASONING`),
  métricas y log JSON por ejecución. `jump bench` mide captura, UIA, ventanas, índice de apps, esperas y flujos.

- **Indicador visual en pantalla (overlay)**: ventana nativa layered, click-through y topmost que muestra
  un borde azul alrededor de **todos los monitores** (o **solo de la ventana/región capturada** cuando se toma
  una captura de zona de interés), la etiqueta «<Aplicación de origen> está controlando tu PC»
  (el nombre sale del `clientInfo` del cliente MCP: OpenCode, Claude, Codex…), un panel con las **últimas 3
  acciones** en el monitor primario y un **cursor celeste con ondas** al enviar clicks/arrastres. Aparece mientras
  se ejecuta un `execute` y unos segundos después; está excluido de las capturas (`WDA_EXCLUDEFROMCAPTURE`),
  así que las screenshots que ve el modelo no lo incluyen. Se desactiva con `JUMP_OVERLAY=0` (ver más abajo).

Pendiente (Fases 3+): WGC para ventanas concretas (hoy: DXGI para monitores/ventanas dentro de un monitor + GDI
para el resto), aprovechar dirty rects para recortar solo zonas cambiadas, OCR opcional para `waitForText`,
enumeración nativa de apps UWP (hoy PowerShell solo si hay que reescanear el índice), suite/benchmark formal de modelos.

## Requisitos

- Windows 10/11 x64, sesión interactiva (no sirve como servicio de sesión 0).
- Rust estable con toolchain MSVC (probado con 1.99) + Visual Studio Build Tools (C++).
- PowerShell 5.1 solo para enumerar apps UWP/MSIX la primera vez (si falla, se omite esa parte).

## Compilar

```powershell
cargo build --release -p jump-mcp
# binario: target\release\jump.exe
cargo test --workspace
```

## Configuración opcional del agente de pruebas (`.env`)

Solo para comandos auxiliares que usan un proveedor de IA. El servidor MCP no necesita clave. Copia `.env.example` a `.env` (ya está en `.gitignore`) y pon tu clave:

```dotenv
OPENCODE_BASE_URL=https://opencode.ai/inference/go/openai/v1
OPENCODE_API_KEY=...
JUMP_AGENT_MODEL=deepseek-v4.1-flash-fast
```

El harness (`jump agent`, `jump models`, `jump doctor`) da prioridad a los valores de `.env` sobre variables
de entorno heredadas, para no usar por accidente otra `OPENCODE_API_KEY` del sistema. El servidor MCP **no
necesita** `.env` ni red: solo `jump agent`/`models`/`doctor` llaman a OpenCode.

### Overlay indicador (variables de entorno)

| Variable | Default | Uso |
|---|---|---|
| `JUMP_OVERLAY` | `1` | `0`/`false`/`off` desactiva por completo el overlay indicador. |
| `JUMP_SOURCE_APP` | (auto) | Fuerza el nombre de la app de origen; si no, en MCP se usa el `clientInfo` del cliente (p. ej. `OpenCode`) y en CLI `JUMP CLI` / `JUMP Agent`. |
| `JUMP_OVERLAY_GRACE_MS` | `5000` | Tiempo que el overlay permanece visible tras terminar la última acción (mientras un script corre siempre está visible). |
| `JUMP_OVERLAY_SHOW_IN_CAPTURE` | `0` | Solo depuración: `1` hace que el overlay sí aparezca en las capturas (para revisar su diseño). |
| `JUMP_CAPTURE` | `auto` | Backend de captura: `auto` (DXGI con fallback a GDI), `dxgi` (falla si no está soportado) o `gdi`. |
| `JUMP_FLOWS_DIR` | `.jump/flows` | Carpeta de flujos guardados (`jump.flows.*`). |
| `JUMP_AGENT_REASONING` | (vacío) | Esfuerzo de razonamiento opcional para `jump agent` (`low`, `medium`, `high`…); `--reasoning` lo sobrescribe. |

La etiqueta, el panel de últimas 3 acciones y el cursor celeste se dibujan con `tiny-skia` + `ab_glyph` en una
ventana Win32 layered (`UpdateLayeredWindow`) que cubre el escritorio virtual. El hilo del overlay solo se crea
al primer uso y se mantiene oculto cuando no hay actividad.

## Usar como servidor MCP

El cliente MCP debe lanzar `jump.exe mcp` por stdio. Ejemplos:

**OpenCode** (`opencode.json`):

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "jump": {
      "type": "local",
      "command": ["C:\\dev\\JUMP\\target\\release\\jump.exe", "mcp"],
      "enabled": true
    }
  }
}
```

**Claude Desktop** (`claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "jump": {
      "command": "C:\\dev\\JUMP\\target\\release\\jump.exe",
      "args": ["mcp"]
    }
  }
}
```

**Codex** (`~/.codex/config.toml`):

```toml
[mcp_servers.jump]
command = 'C:\dev\JUMP\target\release\jump.exe'
args = ["mcp"]
```

Tools expuestas:

- `execute({ code, timeoutMs? })` → `content: [texto, imágenes JPEG…]` + `structuredContent`
  `{ok, result, error, logs, images, timings}`; `isError: true` en fallos.
- `help()` → referencia completa de la API `jump.*`.

Referencia de la API: [`crates/jump-codemode/src/help.md`](../crates/jump-codemode/src/help.md) (también accesible
con `jump.help()` dentro de un script o con la tool `help`).

## Comandos

```powershell
jump doctor                      # diagnóstico: DPI, monitores, captura, ventanas, apps, API OpenCode
jump repl                        # ejecuta JS CodeMode directo (stdin o interactivo); guarda imágenes en .jump\repl
jump apps [query] [--refresh]    # busca en el índice de apps
jump models                      # lista modelos del endpoint OpenCode
jump bench [--runs N] [--json]   # benchmark genérico: captura, UIA, ventanas, apps, esperas, flujos
jump agent "<tarea>" [--model M] [--max-steps N] [--max-tokens T] [--keep-images K] [--timeout-ms MS] [--reasoning low]
```

Ejemplo del harness (resultado real en este equipo, build debug):

```text
> jump agent "Enfoca la ventana 'JUMP Test Pad', escribe 'Hola JUMP 2026', toma una captura y confirma."
step 1 | LLM 1807ms | execute 421ms | ok | 1 img | ...
step 2 | LLM 971ms  | execute 1ms   | ERROR | ... (click sin captura en la misma llamada)
step 3 | LLM 1744ms | execute 1291ms | ok | 2 img | ...
step 4 | LLM 801ms  | final | ok
steps=4 toolCalls=3 llm=5324ms tool=1713ms tokens=9855→620 cost=$0.00325 ok=true
```

Cada ejecución guarda `run.json` y las capturas en `.jump/runs/run-*/` (ignorado por git).

## API `jump.*` (resumen)

```js
await jump.screenshot({ window, monitor, region, quality, maxWidth, includeCursor, attach }) // adjunta imagen
//   window: id | "texto" | /regex/ | {app,title,any} → captura solo esa ventana; region relativa a ella
//   -> {width, height, screen, window, backend:"dxgi"|"gdi", captureMs, encodeMs, totalMs, ...}
await jump.uia.tree({ window, role, name, value, equals, contains, interactiveOnly, includeText, maxElements })
await jump.uia.query(opts); await jump.uia.find(target)          // consulta estructurada / primer match
await jump.uia.setValue(id, "texto"); await jump.uia.click(id); await jump.uia.invoke(id)
await jump.uia.fill("Etiqueta", "texto", { window }); await jump.uia.clickText("Aceptar", { role: "button" })
await jump.waitForElement({ window, role, name, value, enabled, timeoutMs, pollMs }) // -> {found, window, elapsedMs}
await jump.waitForValue({ window, role, name, equals | contains | value, timeoutMs })  // value: string | RegExp
await jump.waitForWindowClosed(sel); await jump.waitForFocus(sel)
await jump.actAndVerify(async () => { ...acción... }, { expect: "change"|"element"|"value"|"window"|"windowClosed"|"focus", retries: 0 })
await jump.launch("notepad", { args, cwd, waitForWindow, timeoutMs }); await jump.waitForWindow(sel, { timeoutMs })
await jump.observe(async () => { await jump.click(640, 360); }, { timeoutMs: 3000 }) // mark + acción + esperar cambio
const m = await jump.mark(); await jump.waitForChange({ since: m.id }); await jump.waitForChange({ timeoutMs })
await jump.flows.list(); await jump.flows.save(name, code, { description }); await jump.flows.run(name, args)
await jump.click(x, y, { button, count, modifiers, screen })   // coords: espacio de la captura de ESTA llamada
await jump.move(x, y, opts); await jump.drag(from, to, opts); await jump.scroll(x, y, dy, dx, opts)
await jump.press("ctrl+shift+t"); await jump.type("texto"); await jump.keyDown("shift"); await jump.keyUp("shift")
await jump.windows("texto" | {app,title,any,id}); await jump.focus(id | "texto" | {app,title,any})
await jump.state(); await jump.monitors(); await jump.apps("calc"); await jump.clipboard.read()/write(t)
help(); await jump.help()
```

Detalles, opciones y ejemplos en [`help.md`](../crates/jump-codemode/src/help.md).

## Aprendizajes de Windows (clave para que funcione bien)

- **Atajos localizados en español**: en Windows en español, las apps clásicas (Bloc de notas, WordPad,
  Office, parte de Win32) derivan los atajos de las etiquetas del menú: en el Bloc de notas `Ctrl+A` = **Abrir**,
  `Ctrl+E` = Seleccionar todo, `Ctrl+G` = Guardar, `Ctrl+B` = Buscar. Chrome/Edge, VS Code y la mayoría de
  apps Electron mantienen los atajos estándar (Ctrl+A seleccionar todo, Ctrl+L barra, Ctrl+F buscar).
  JUMP lo documenta en `help` y en el prompt del agente.
- **Tipeo**: `jump.type` usa el portapapeles + Ctrl+V por defecto (rápido y exacto; normaliza saltos de línea
  a CRLF). Enviar Unicode en ráfaga a WinUI/Notepad pierde caracteres; `{method:"unicode"}` espacia 12 ms por
  carácter por defecto. Si un campo rechaza pegado, usar `{method:"unicode"}`.
- **Coordenadas**: cada `execute` arranca sin espacio de captura. Haz `jump.screenshot()` en la misma llamada
  antes de clickear por coordenadas de imagen (el servidor mapea imagen→pantalla), o pasa `{screen:true}` para
  usar píxeles físicos.
- **UIPI / elevación**: `SendInput` no cruza a ventanas elevadas; para controlar apps como administrador,
  ejecuta `jump` elevado. UAC/escritorio seguro/bloqueo no son automatizables.
- **Bloc de notas restaura pestañas** de sesiones anteriores: si aparece contenido previo, abre una pestaña
  nueva (botón «+» o Ctrl+N) antes de escribir.
- **Rendimiento actual (release, DXGI, 1600x900→1280x720)**: captura ~2–6 ms cuando hay fotograma nuevo
  (caché instantánea si no cambió nada; primera captura ~50 ms por inicializar D3D11/Duplication), resize ~4–7 ms,
  JPEG ~6–7 ms, total ~15–20 ms por captura; 1080p nativo ~30 ms. `jump doctor` y `jump bench` reportan el backend
  y los tiempos reales en este equipo. Si DXGI no está disponible (algunas VMs/RDP), cae solo a GDI BitBlt.
- **Portapapeles**: `jump.type` (auto/paste) sobrescribe el portapapeles salvo `restoreClipboard:true`.
- **UIA y ventanas**: los ids de `uia.tree/query/find` se guardan en un snapshot cacheado (30 s) y se invalidan al
  pedir otro árbol; tras un cambio de UI hay que volver a inspeccionar. `uia.fill` asocia etiquetas `text` con el
  campo editable más cercano (misma fila a la derecha, debajo alineado o a la izquierda) y falla con mensaje claro
  si no lo encuentra. El árbol omite controles espejo (mismo rol+rect), chrome de título y nombres internos
  `System.Windows.Automation.*`.

## Seguridad y alcance

- `.env` está ignorado por git (verificado); no hay claves en el código ni en la documentación. Rota cualquier
  clave que se haya compartido en un chat.
- El sandbox JS no expone filesystem, red ni procesos: solo `jump.*`, `console` y `help`. Los flujos guardados
  (`jump.flows.*`) son archivos JS locales en `.jump/flows/` que el sandbox puede leer/ejecutar/guardar (nombres
  validados, sin rutas); un agente con control real de ratón/teclado puede ejecutar acciones reales: úsalo en una
  sesión/VM de pruebas.
- `jump agent` envía las capturas de pantalla al endpoint configurado (OpenCode); revisa la política de
  privacidad del proveedor.
- Esta fase está pensada para escritorio local en una sesión interactiva; el transporte HTTP y el modo
  `--dry-run` quedan para fases posteriores.



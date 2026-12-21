# JUPM — Plan de arquitectura (borrador v0.1)

> JUPM (*Just Use My PC*): servidor MCP de computer use para Windows, escrito en Rust,
> optimizado para latencia y con enfoque **CodeMode**.

## 1. Objetivo y principios

1. **Minimizar turnos del modelo.** Cada turno de inferencia cuesta cientos de ms a varios segundos;
   una acción de JUPM cuesta micro/milisegundos. La mayor ganancia está en que un solo tool call
   ejecute un guion completo (abrir app → esperar → escribir → capturar → devolver texto + imagen).
2. **Rust nativo contra Win32** (`windows` crate). Sin Electron, sin Node, sin procesos auxiliares
   en el camino caliente. Un solo binario, arranque rápido, cero overhead de runtime.
3. **CodeMode:** exponer 1–2 herramientas MCP (`execute`, `help`) en lugar de 20–30 tools atómicos.
   El modelo escribe JavaScript que orquesta la API `jump.*` dentro de un sandbox QuickJS.
4. **Medir todo.** Cada ejecución registra timings (captura, encode, input, esperas, inferencia, tokens)
   para optimizar con datos.

## 2. API de OpenCode (verificada)

- `GET {OPENCODE_BASE_URL}/models` → 200 con 40+ modelos (metadatos: contexto, modalidades, tools, reasoning, coste).
- `POST {OPENCODE_BASE_URL}/chat/completions` requiere:
  - `Authorization: Bearer <OPENCODE_API_KEY>`
  - `x-opencode-session: <id estable por conversación>` (sin él devuelve 400 `MissingSessionID`)
  - `User-Agent` propio (p. ej. `JUMP/0.1`), no el genérico del SDK.
- Verificado con `deepseek-v4.1-flash-fast`:
  - Tool calling (`finish_reason: "tool_calls"`) funciona.
  - Visión funciona (imagen `data:image/png;base64,...` en mensaje `user`).
  - Imágenes dentro de un mensaje `role: "tool"` con `content: [{type:"text"}, {type:"image_url"}]` funcionan.
  - Devuelve `reasoning_content` y `usage.opencode` (coste/allowance); `max_tokens` incluye tokens de razonamiento.
- Credenciales en `.env` (ignorado por git; ver `.env.example`). **No commitear.**
- Modelo por defecto propuesto para pruebas: `deepseek-v4.1-flash-fast` (descrito para computer use,
  visión + tools + 1M contexto). Candidatos a comparar: `gpt-6-luna`, `grok-4.7`, `claude-haiku-5-5`,
  `qwen3.8-flash`, `gemini-4-argon`, `glm-5.3-flash`.

## 3. Estructura del workspace

```
JUMP/
├─ Cargo.toml                  # workspace
├─ crates/
│  ├─ jump-core/               # control de Windows: captura, input, ventanas, apps, estado
│  ├─ jump-mcp/                # binario `jump`: MCP server + runtime CodeMode (QuickJS)
│  └─ jump-agent/              # harness de pruebas contra la API OpenAI-compatible de OpenCode
├─ docs/PLAN.md
├─ .env                        # ignorado
└─ .env.example
```

Subcomandos del binario `jump`:

- `jump mcp` → servidor MCP por stdio (transporte principal para clientes MCP).
- `jump mcp --http 127.0.0.1:PORT` → Streamable HTTP (fase posterior).
- `jump agent "<tarea>"` → ejecuta el harness contra OpenCode (modelo configurable).
- `jump doctor` → comprueba DPI awareness, backend de captura, elevación, monitores, API.
- `jump repl` → REPL de desarrollo para probar scripts `jump.*` sin modelo.

## 4. Capa Windows (`jump-core`)

| Capacidad | Técnica primaria | Fallback / notas |
|---|---|---|
| Captura pantalla | **DXGI Desktop Duplication** (`IDXGIOutputDuplication`, D3D11): staging texture reutilizada, dirty rects, ~5–15 ms 1080p | **GDI BitBlt** (`GetDC(NULL)` + `CAPTUREBLT` + `GetDIBits`): simple y funciona en RDP/VNC/adaptadores raros; primer backend del MVP. WGC (`windows-capture`) para capturar una ventana oculta (fase 4) |
| Cursor en captura | Composición manual con `GetCursorInfo` + `DrawIconEx` (DXGI no incluye cursor) | Opcional `includeCursor:false` |
| Post-proceso | `fast_image_resize` (SIMD) → JPEG (`jpeg-encoder` puro; `turbojpeg`/libjpeg-turbo si instalamos cmake/nasm) | PNG opcional para texto nítido; calidad ~78 |
| Coordenadas / DPI | Manifest + `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`; todo en píxeles físicos | Multi-monitor vía escritorio virtual |
| Ratón | `SendInput` con `MOUSEEVENTF_ABSOLUTE \| VIRTUALDESK` (0..65535); click/drag/scroll con botones y modificadores; `SetCursorPos` solo si hace falta | `PostMessage` a un hwnd (background) como opción futura |
| Teclado | `SendInput` con scancodes (`KEYEVENTF_SCANCODE` + `EXTENDEDKEY`) para combos/teclas; `KEYEVENTF_UNICODE` para texto; pegar con portapapeles (Ctrl+V) para textos largos | `keyDown`/`keyUp` para mantener pulsado |
| Ventanas | `EnumWindows`, `GetWindowTextW`, `GetClassNameW`, `GetWindowThreadProcessId`, `DwmGetWindowAttribute` (bounds reales, cloaked), `IsIconic`, `QueryFullProcessImageNameW` | Resolver procesos UWP (`ApplicationFrameHost` → ventana hija real) |
| Foco / lanzar | `SetForegroundWindow` (con `AttachThreadInput`/restore si está minimizada), `ShellExecuteExW` para .exe/.lnk/URL/`shell:AppsFolder\<AUMID>` | Devolver pid + ventana nueva opcional |
| Estado | Monitor API (`EnumDisplayMonitors`, `GetDpiForMonitor`), `GetCursorPos`, foreground window, `GetLastInputInfo` (idle), memoria (`GlobalMemoryStatusEx`), energía, hora, flags de elevación/bloqueo | `jump.state()` compacto por defecto |
| Apps disponibles | Índice en segundo plano y cacheado: accesos directos del Menú Inicio (`.lnk` vía COM `IShellLinkW`) + registro `App Paths` + `SearchPathW` (PATH) + ventanas/procesos en ejecución; UWP vía `shell:AppsFolder`/lista cacheada | `jump.apps(query)` instantáneo tras el primer escaneo |
| Portapapeles | Win32 `OpenClipboard`/`SetClipboardData(CF_UNICODETEXT)` con reintentos | `arboard` si simplifica |
| Esperas | `wait(ms)`, `waitForWindow(...)`, `waitForChange({region})` (diferencia de imagen/dirty rects, sin turno de modelo) | Timeouts con cancelación |

### Notas críticas

- **UIPI:** `SendInput` no cruza a ventanas de mayor integridad; para apps elevadas JUPM debe correr elevado.
  La pantalla de UAC / escritorio seguro / bloqueo no se pueden automatizar (limitación del SO).
- **Coordenadas:** `screenshot()` devuelve `{width, height, monitor, scale}` y `click(x,y)` usa por defecto
  el espacio de píxeles de la última captura (el servidor mapea a pantalla). Si la imagen se mantiene
  ≤1280 px de ancho, los clientes/APIs no la reescalan y las coordenadas no se desfasan.
- **DXGI** puede fallar en sesiones RDP/VM; por eso GDI es fallback permanente y `jump doctor` lo detecta.
- **Juegos/anti-cheat:** `SendInput` puede ser ignorado por juegos RawInput/DirectInput exclusivos;
  no es objetivo del MVP (driver tipo Interception solo si se pide).

## 5. CodeMode (`jump-mcp`)

Herramientas MCP expuestas (todas las demás capacidades viven dentro de `execute`):

- `execute({ code, timeoutMs? })` — ejecuta JS en QuickJS (`rquickjs`) con el objeto global `jump`
  (implementado con `timeoutMs` camelCase; se acepta `timeout_ms` como alias).
- `help()` — referencia completa de la API (`crates/jump-codemode/src/help.md`). También disponible como
  `help()` / `jump.help()` dentro de un script.

Garantías del sandbox (implementadas):

- Solo existe `jump.*` + `console`/`help`/`return`/`await`; sin filesystem, red ni procesos.
- Límite de tiempo con interrupción de QuickJS (default 30 s, `timeoutMs` hasta 600 s), memoria 128 MB,
  máximo 8 capturas adjuntas por llamada, 200 líneas de log. Los scripts de una misma llamada MCP corren
  en un hilo bloqueante propio; las llamadas `jump.*` son síncronas por debajo.
- Errores/timeout devuelven mensajes accionables con la línea del usuario remapeada (`jump_code.js:N`).

API JS implementada (ver `help.md` para detalle completo):

```ts
await jump.screenshot({ monitor?, region?, quality?, maxWidth?, includeCursor?, attach? })
// Ratón: x,y en píxeles de una captura adjunta en ESTA misma llamada (o {screen:true} = píxeles físicos).
await jump.click(x, y, { button?, count?, modifiers?, holdMs?, gapMs?, screen? })
await jump.move(x, y, { durationMs?, screen? }); await jump.drag(from, to, opts?); await jump.scroll(x, y, dy, dx?, opts?)
// Teclado
await jump.type("texto", { method?: "auto" | "unicode" | "paste", delayMs?, restoreClipboard? })
//   auto/paste = portapapeles + Ctrl+V (rápido y exacto; normaliza \n a CRLF). unicode = 12 ms/car por defecto.
await jump.press("ctrl+shift+t"); await jump.keyDown("shift"); await jump.keyUp("shift")
// Ventanas / apps
await jump.windows() | jump.windows("texto") | jump.windows({ app?, title?, any?, id? })
await jump.focus(id | "texto" | { app?, title?, any?, id? }); await jump.launch("notepad", { args?, cwd? })
await jump.waitForWindow(sel, { timeoutMs?, pollMs? })
await jump.observe(async () => { ...acción... }, { timeoutMs?, region?, threshold? })  // mark + acción + esperar cambio
const m = await jump.mark(); await jump.waitForChange({ since: m.id, ... }); await jump.waitForChange({ timeoutMs? })
// Estado / utilidades
await jump.state(); await jump.monitors(); await jump.apps(query | { query?, refresh? })
await jump.clipboard.read() /* string */; await jump.clipboard.write("..."); await jump.wait(ms)
```

Resultado MCP de `execute` (implementado):

- `content`: `[ {type:"text", text: <valor retornado + logs>}, {type:"image", data:<base64>, mimeType:"image/jpeg"}, ... ]`
- Cada `jump.screenshot()` adjunta su imagen en orden; `attach:false` permite capturas internas sin gastar tokens
  (y sin actualizar el espacio de coordenadas).
- `structuredContent`: `{ok, result, error, logs, images, timings:{totalMs, screenshots, screenshotsMs, hostCalls}}`.
- `isError: true` en errores/timeout; el texto incluye traza de la línea del usuario y logs.
- Imágenes antiguas: el harness conserva solo las últimas (`keep_images`, default 2) y las reemplaza por una nota.

Ejemplo de una sola llamada MCP:

```js
await jump.focus("JUMP Test Pad");
await jump.screenshot();               // establece espacio de coordenadas para clicks por imagen
await jump.click(430, 205);
await jump.type("Hola desde JUPM");    // pega por portapapeles (auto)
await jump.wait(200);
await jump.screenshot();               // segunda imagen adjunta: verificación
return "Ventana enfocada y texto escrito";
```

### Hallazgos de localización (Windows en español)

- Notepad/WordPad/Office y apps Win32 clásicas usan atajos derivados del menú traducido:
  el Bloc de notas tiene `Ctrl+A` = Abrir, `Ctrl+E` = Seleccionar todo, `Ctrl+G` = Guardar, `Ctrl+B` = Buscar.
  Navegadores/Electron/VS Code mantienen los atajos estándar. El prompt del agente y `help` lo advierten.
- En Notepad (WinUI/TSF), enviar `KEYEVENTF_UNICODE` en ráfaga pierde caracteres; el método `auto` pega por
  portapapeles (verificado exacto en Notepad y WinForms) y `unicode` usa 12 ms/carácter por defecto.
- `waitForChange` usa una rejilla 128x72 con promedio por celda y `pixelDelta=16`: detecta scroll/texto;
  el umbral por defecto `0.0004` (~4 celdas) ignora el parpadeo del caret. `mark` + `since` detecta cambios
  inmediatos o tardíos de una acción; `observe(action, opts)` lo encapsula.
- La primera llamada a `jump.apps()` tarda ~1–1.5 s (escaneo COM de .lnk + PowerShell `Get-StartApps`);
  después queda cacheada en memoria.

## 6. Harness de agente (`jump-agent`)

- Cliente HTTP (`reqwest`) contra `POST {OPENCODE_BASE_URL}/chat/completions` con `x-opencode-session`
  estable y `User-Agent: JUMP/<versión>`.
- El prompt de sistema explica CodeMode, convenciones de coordenadas y buenas prácticas
  (agrupar acciones, esperar cambios, devolver texto corto).
- Loop: mensaje del usuario → `tool_calls` → ejecuta `execute` en el mismo core (in-process, sin pasar
  por stdio; opcionalmente `--via-mcp` para probar el transporte real) → responde `role:"tool"` con
  `[texto, image_url(data URL)]` → repite hasta `finish_reason: "stop"` o límite de pasos.
- Gestión de contexto: reemplazar capturas viejas por texto; mantener solo las últimas N imágenes.
- Métricas por tarea: pasos, latencia de inferencia vs. tiempo de ejecución JUPM, tokens, coste
  (`usage.opencode`), capturas adjuntas; salida JSON en `.jump/runs/`.
- Suite de tareas benignas y repetibles: abrir Notepad y escribir; Calculadora; Paint; navegar a una
  página local y reportar un dato visible; Explorer; ajustes. Comparar modelos y ajustar la API según resultados.

## 7. Fases

1. **Fase 0 — Base (hecha):** git init, `.gitignore`, `.env`/`.env.example`, API de OpenCode verificada.
2. **Fase 1 — MVP funcional (HECHA):** DPI awareness, captura GDI + JPEG, `SendInput` ratón/teclado
   (click/doble/drag/scroll/press/type paste/unicode), `state/windows/monitors/focus/launch/wait`,
   índice de apps (lnk/UWP/running + alias EN/ES), portapapeles, `waitForChange`/`mark`/`observe`,
   sandbox QuickJS con `execute`/`help`, servidor MCP stdio verificado con cliente JSON-RPC, `jump doctor`,
   `jump repl`, `jump agent` (harness OpenCode con imágenes inline y poda de historial) y pruebas unitarias.
   Validado end-to-end: tarea "JUMP Test Pad" con `deepseek-v4.1-flash-fast` en 4 turnos / 3 tool calls /
   5.3 s de LLM / 1.7 s de herramienta / ~$0.0033; además MCP stdio devolvió texto + imagen JPEG y manejó
   error JS y timeout de 400 ms en 0.40 s. (Captura GDI debug ~30–50 ms por frame 1600x900→1280x720.)
   **Overlay indicador** (`jump-core::overlay`): borde azul en todos los monitores, etiqueta
   «<Origen> está controlando tu PC» (nombre del `clientInfo` MCP; verificado en vivo con OpenCode:
   «OpenCode está controlando tu PC»), panel con las últimas 3 acciones y cursor celeste con ondas para
   clicks/arrastres. Excluido de las capturas con `WDA_EXCLUDEFROMCAPTURE` (verificado). Se controla con
   `JUMP_OVERLAY=0`, `JUMP_SOURCE_APP`, `JUMP_OVERLAY_GRACE_MS` (default 5000) y, solo para depuración
   visual, `JUMP_OVERLAY_SHOW_IN_CAPTURE=1`. Con capturas de ventana/región (`screenshot({window, region})`)
   el contorno azul y la etiqueta se dibujan **solo alrededor de esa zona de interés** (el panel de acciones
   se mueve abajo si la zona lo taparía); al volver a una captura completa se restauran todos los monitores.
   **Eficiencia**: `screenshot({window})` (y `region` relativa a la ventana), `jump.uia.tree({window})` para
   descubrir campos/botones (role, name, value, rect) sin imagen y `jump.uia.setValue/click/invoke(id)`;
   el prompt del agente y `help.md` promueven flujos completos en un solo `execute`. Verificado con Test Pad
   (árbol UIA, setValue por teclado, click, captura por ventana/región y overlay enfocado).
3. **Fase 2 — Velocidad y eficiencia (HECHA en su mayoría):**
   - **DXGI Desktop Duplication** (`capture.rs`): dispositivo D3D11 + `IDXGIOutputDuplication` por monitor,
     textura staging reutilizada, caché del último fotograma por monitor (si `AcquireNextFrame(0)` no trae
     fotograma nuevo se reutiliza el cacheado), recorte por región y composición manual del cursor
     (`GetCursorInfo`/`ICONINFO` + blend alfa o máscara AND/XOR). Fallback automático a GDI BitBlt si el
     adaptador/sesión no lo soporta; `JUMP_CAPTURE=auto|dxgi|gdi`; la captura reporta `backend`.
     Medido en este equipo (release, 1600x900→1280x720): captura ~2–6 ms (1ª ~50 ms por init), resize ~4–7 ms,
     JPEG ~6–7 ms, total ~15–20 ms (1080p nativo ~30 ms). Dirty rects de DXGI aún no se usan para recortar
     zonas cambiadas (pendiente).
   - **Esperas por condición**: `waitForElement`, `waitForValue` (string/RegExp, polling 60 ms),
     `waitForWindowClosed`, `waitForFocus`, `launch(app, {waitForWindow})` y `actAndVerify(action, {expect,
     retries?})` con verificación por cambio visual / elemento / valor / ventana / cierre / foco.
   - **UIA compacta y cacheada**: dedupe de controles espejo (rol+rect), sin chrome de título ni nombres
     internos, filtros `role/name/value/equals/contains/enabled/focused/interactiveOnly/includeText/maxElements`,
     `uia.query/find/clickText/fill`, snapshot cacheado (TTL 30 s) para acciones por id sin re-enumerar.
   - **Índice de apps**: caché en disco (`%LOCALAPPDATA%\JUMP\apps-cache.json`, TTL 12 h) + precalentamiento
     en hilo de fondo al arrancar MCP/agente/REPL.
   - **Flujos guardados**: `jump.flows.save/list/run/read/remove` en `.jump/flows/*.js` (o `JUMP_FLOWS_DIR`).
   - **Benchmark y agente**: `jump bench [--runs N] [--json]` (captura, UIA, ventanas, apps, esperas, flujos,
     sobrecarga del sandbox) y `--reasoning`/`JUMP_AGENT_REASONING` en `jump agent`.
4. **Fase 3 — Agente de pruebas (bases hechas):** harness `jump-agent` operativo; falta la suite de
   tareas repetible y la comparativa de modelos (`glm-5.3-flash`, `minimax-m3.1-flash`, `claude-haiku-5-5`,
   `kimi-k3.1-pro-fast`, etc.) con datos agregados.
5. **Fase 4 — Cobertura:** enumeración nativa de apps UWP (sin PowerShell), WGC para ventanas concretas,
   `--dry-run`, transporte HTTP, OCR opcional para `waitForText`, dirty rects de DXGI para regiones cambiadas.
   Mejoras menores: `close_window`/`minimize`/`maximize` explícitos, drag más fino.

## 8. Riesgos y decisiones abiertas

- Clave de API expuesta en el chat: está solo en `.env` ignorado; **rotarla al terminar las pruebas**.
- `.env` tiene prioridad sobre variables de entorno heredadas en el harness (descubierto porque el entorno
  de la sesión traía otra `OPENCODE_API_KEY` cuyo cupo Go estaba agotado y devolvía 402).
- Elevación: por defecto JUPM corre con privilegios normales; para apps admin se ejecuta elevado.
- `jump-agent` y el servidor MCP comparten el mismo contrato de `execute`, así las pruebas con modelos
  validan exactamente lo que verán los clientes MCP.
- Sin `cmake` en el equipo: si queremos libjpeg-turbo nativo hay que instalarlo (o usar `jpeg-encoder` puro).

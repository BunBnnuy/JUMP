# Auditoría de seguridad — JUPM (MCP de computer use)

Fecha: 21 de diciembre de 2026. Alcance: código fuente del workspace (crates `jump-mcp`, `jump-codemode`, `jump-core`, `jump-agent`) y el binario `target\release\jump.exe` ya compilado. **Solo auditoría: no se modificó código de producto.**

El servidor MCP **aísla JavaScript del sistema** (QuickJS no expone `std`, `os`, `fs`, `fetch` ni `process`), pero **no aísla al agente del escritorio**. Quien pueda llamar a `execute` controla ratón, teclado, portapapeles, capturas, UI Automation y `ShellExecute`. No hay confirmación, allowlist ni modo de solo lectura. En la práctica, una inyección de prompt equivale a acciones reales en la sesión de Windows.

## Método

Revisión estática de:

- `crates/jump-mcp/src/main.rs` — tools MCP, overlay, harness.
- `crates/jump-codemode/src/lib.rs` y `prelude.js` — sandbox y puente host.
- `crates/jump-core/src/{apps,windowing,clipboard,input,uia,controller,overlay,encode,state}.rs` — acciones nativas.
- `crates/jump-agent/src/lib.rs` — envío de capturas y clave a OpenCode.
- `docs/PLAN.md`, `README.md`, `crates/jump-codemode/src/help.md`, `.gitignore`, `.env.example`.
- `rquickjs` 0.15 (`Context::full` = `JS_NewContext`, sin feature `loader`) y `rmcp` 3.16 (límite de línea stdio 16 MB).

Comprobaciones en el REPL (`jump.exe repl`), sin lanzar procesos ni leer el portapapeles real:

- `std`, `os`, `scriptArgs`, `process`, `require` y `fetch` son `undefined`.
- `import('std')` falla con `could not load module 'std'`.
- `Object.isFrozen(jump)` es `true` y `__jump_host_call` no está en el global.
- `jump.flows.read` rechaza `../secret`, `..\secret`, `foo/bar`, `foo\bar`, `C:/Windows/notepad` y `.hidden`.

## Modelo de amenaza

El servidor MCP habla por **stdio**. El cliente (OpenCode, Claude Desktop, Codex, etc.) lanza `jump.exe mcp`. El atacante relevante no es Internet contra un puerto abierto, sino:

1. Un modelo manipulado por contenido en pantalla, títulos de ventana, valores UIA o texto pegado.
2. Otro proceso de la misma sesión que escriba la caché de apps o los flujos guardados.
3. `jump` elevado leyendo archivos que un proceso de integridad media puede modificar.

La clave `OPENCODE_API_KEY` solo la usan `jump agent`, `jump models` y `jump doctor`. El servidor MCP no la necesita.

## Lo que sí está bien resuelto

- QuickJS no expone módulos de sistema. El puente `__jump_host_call` se borra del global al arrancar el prelude y `jump` queda congelado (`crates/jump-codemode/src/prelude.js`).
- Nombres de flujo: solo ASCII alfanumérico, `_`, `-` y `.`; máximo 64 caracteres; se rechazan `.` inicial, `..`, `/` y `\`. El archivo es siempre `<nombre>.js` bajo el directorio de flujos (`crates/jump-codemode/src/lib.rs`, `valid_flow_name` / `flow_path`).
- Límites del runtime JS: 128 MB de heap, pila 1 MB, timeout por defecto 30 s (máximo 600 s), 8 capturas adjuntas, 200 líneas de log.
- Transporte actual: solo stdio. `docs/PLAN.md` deja el HTTP (`jump mcp --http`) para una fase posterior; **no está implementado**.
- `.env` y `.env.*` están en `.gitignore` (se conserva `.env.example`). No hay claves en el código ni en la documentación de ejemplo.
- El script de PowerShell que enumera UWP (`Get-StartApps`) es una cadena fija. No interpola entrada del modelo.
- `ShellExecuteEx` separa archivo y parámetros (`lpFile` / `lpParameters`), así que un nombre de app no se concatena en una línea de `cmd.exe` salvo el caso `shell:` documentado más abajo.
- El overlay se excluye de las capturas con `WDA_EXCLUDEFROMCAPTURE` (salvo `JUMP_OVERLAY_SHOW_IN_CAPTURE=1`).
- En modo debug del agente, el header `Authorization` se redacta antes de imprimirlo.

La documentación afirma que el sandbox no tiene filesystem, red ni procesos (`crates/jump-codemode/src/help.md`, `docs/PLAN.md` §5). Eso es cierto para las APIs de QuickJS. `jump.launch`, `jump.flows.*` y el control del escritorio sí cruzan esa frontera. El README lo reconoce en «Seguridad y alcance»; `help.md` y el plan lo presentan como garantía absoluta.

## Resumen

| Severidad | Hallazgo |
|---|---|
| Crítica | `jump.launch` ejecuta cualquier ruta, URL, UNC o handler de protocolo vía `ShellExecuteEx`. |
| Crítica | `execute` no tiene política, allowlist, confirmación ni dry-run. Una inyección de prompt se convierte en acciones reales. |
| Alta | Caché `%LOCALAPPDATA%\JUMP\apps-cache.json` sin integridad: envenenable, y peligrosa si `jump` está elevado. |
| Alta | Flujos JS en disco (`jump.flows.save` / `run`): persistencia y ejecución de código plantado. |
| Alta | `jump.clipboard.read()` entrega el texto del portapapeles al modelo. |
| Alta | UIA lee `ValuePattern` de campos editables sin comprobar `IsPassword`. |
| Alta | Capturas de monitor o escritorio (y su envío a OpenCode en `jump agent`) exponen lo que haya en pantalla. |
| Media | `keyDown` no se libera al terminar el script o al hacer timeout. |
| Media | El timeout de QuickJS no corta llamadas host largas (captura, UIA, `ShellExecute`, portapapeles). |
| Media | `code` de `execute` puede llegar hasta el tope de línea de rmcp (16 MB). |
| Media | `jump.type` pisa el portapapeles salvo `restoreClipboard: true`. |
| Media | La etiqueta del overlay se falsifica con `clientInfo`; `JUMP_OVERLAY=0` la oculta. |
| Media | `OPENCODE_BASE_URL` no exige HTTPS ni host permitido; el `.env` se busca subiendo directorios. |
| Media | Artefactos de `jump agent` guardan JS, previews y capturas en claro. |
| Baja | `powershell.exe` se resuelve por `PATH`. |
| Baja | JPEG castea ancho/alto a `u16`; no hay tope de píxeles de captura. |
| Baja | `flows.list` / `flows.save` no limitan el tamaño de los `.js`. |

## Hallazgos

### 1. Crítica — lanzamiento de procesos, URLs y protocolos sin restricción

`Controller::launch` resuelve el nombre y llama a `shell_execute` (`crates/jump-core/src/controller.rs`). `shell_execute` usa `ShellExecuteExW` con verbo `open` (`crates/jump-core/src/windowing.rs`).

Si el nombre contiene `\`, `/`, `:` o `"`, se trata como destino directo y no pasa por el índice del Menú Inicio (`resolve_launch_target` en `crates/jump-core/src/apps.rs`):

- ejecutables y scripts (`.exe`, `.bat`, `.cmd`, `.ps1`, `.js`, `.vbs`, `.hta`, `.lnk`);
- rutas UNC (`\\servidor\recurso\...`);
- URLs `https:`, `http:`, `file:`;
- handlers `ms-*` y `shell:AppsFolder\...`.

`args` y `cwd` los elige el script. `help.md` lo documenta como capacidad (`path, URL or shell:AppsFolder id`).

Para destinos que empiezan por `shell:`, el código concatena destino y argumentos y los pasa a `explorer.exe`:

```text
owned = format!("{} {}", target, args)
("explorer.exe", Some(owned))
```

Un `launch` envenenado (véase el hallazgo 3) puede inyectar argumentos extra de Explorer.

El mismo efecto se consigue sin `launch`: `jump.press("win+r")` más `jump.type(...)` abre Ejecutar. Es computer use, no un bug de parsing, y no hay capa que lo impida.

### 2. Crítica — `execute` es una capacidad de control total, sin política

El servidor MCP expone dos tools: `execute` y `help` (`crates/jump-mcp/src/main.rs`). `help` solo devuelve el markdown de la API. Toda la potencia está en `execute({ code, timeoutMs? })`.

No hay:

- allowlist de aplicaciones, teclas o ventanas;
- confirmación humana por acción destructiva;
- modo `--dry-run` (el plan lo deja para fases posteriores);
- separación entre «inspeccionar» y «actuar».

El resultado (texto UIA, títulos, logs, JPEG) vuelve al modelo. Un sitio, un título de ventana o un valor de control puede contener instrucciones. El servidor las ejecutará si el modelo las convierte en JavaScript. Este es el canal clásico de inyección de prompt en agentes de computer use.

La autenticación es «quien lanzó el proceso posee stdin/stdout». Es coherente con stdio local. El día que exista `jump mcp --http` (mencionado en `docs/PLAN.md`), el mismo binario sin auth sería control remoto del PC.

### 3. Alta — caché de apps sin integridad (y escalada si `jump` está elevado)

`load_disk_cache` (`crates/jump-core/src/apps.rs`) lee `%LOCALAPPDATA%\JUMP\apps-cache.json` (o `%TEMP%\jump-apps-cache.json`). Solo comprueba:

- `version == 1`;
- `created_at` dentro del TTL de 12 h (con 300 s de margen hacia el futuro);
- que `apps` no esté vacío.

No firma el archivo, no comprueba que el `.lnk` siga en el Menú Inicio ni que `launch` / `target` estén bajo directorios de programas. `resolve_launch_target` usa esas rutas cuando el nombre no es «directo».

Cualquier proceso de la misma sesión puede reescribir la caché. `jump.launch("notepad")` lanzaría entonces el destino plantado, durante hasta 12 horas, hasta un `--refresh`.

El README indica ejecutar `jump` elevado para controlar apps elevadas. En ese caso LocalAppData sigue siendo el del usuario, escribible por un proceso de integridad media. El proceso elevado ejecutaría el payload. Lo mismo aplica a los flujos (hallazgo 4) si el directorio de flujos es escribible por integridad media.

### 4. Alta — flujos guardados: persistencia y ejecución de JS plantado

`jump.flows.save/list/read/remove/run` viven en el host, no en QuickJS (`crates/jump-codemode/src/lib.rs`). El directorio es `JUMP_FLOWS_DIR` o `.jump/flows` relativo al cwd. El nombre está filtrado; el contenido no.

`flows.run` lee el archivo y lo evalúa en el mismo sandbox:

```javascript
const fn = new Function('args', 'return (async () => {\n' + src + '\n})();');
```

(`crates/jump-codemode/src/prelude.js`)

Un modelo inyectado puede guardar un flujo y volver a ejecutarlo en sesiones posteriores. Un proceso local que escriba un `.js` de nombre válido en ese directorio consigue que el agente lo ejecute. Ese JS tiene las mismas APIs `jump.*`, incluido `launch`. Si `jump` está elevado, el código corre dentro del proceso elevado.

`JUMP_FLOWS_DIR` no se valida: el operador (o el cliente MCP, que controla el entorno del proceso) puede apuntarlo a cualquier carpeta, y `flows.save` creará `<nombre>.js` ahí.

El filtro de nombres **sí** impide path traversal. Eso se verificó en el REPL.

### 5. Alta — lectura del portapapeles hacia el modelo

`clipboard.read` llama a `GetClipboardData(CF_UNICODETEXT)` y devuelve el texto al script, y por tanto al cliente MCP (`crates/jump-core/src/clipboard.rs`, puente en `jump-codemode`). El tope de lectura es 8 000 000 unidades UTF-16 (~16 MB).

Contraseñas, tokens y códigos 2FA copiados quedan expuestos al modelo y al proveedor si se usa `jump agent`. `jump doctor` solo imprime el número de caracteres, no el texto.

### 6. Alta — valores UIA de campos de contraseña

Al recorrer el árbol, los controles edit / combobox / slider / spinner leen `ValuePattern.CurrentValue` (`crates/jump-core/src/uia.rs`, `collect_entries`). No se consulta `CurrentIsPassword`.

Si la aplicación expone el valor (no todos los campos de contraseña lo hacen; algunos devuelven vacío o viñetas), el secreto entra en el árbol, se trunca a 200 caracteres y puede volver al modelo. 200 caracteres bastan para la mayoría de contraseñas y tokens.

`uia.setValue(..., { pattern: true })` además puede escribir el secreto con `ValuePattern.SetValue` sin pasar por el teclado.

### 7. Alta — capturas de pantalla completas y exfiltración al LLM

`jump.screenshot()` por defecto captura el monitor primario e incluye el cursor. `monitor: "all"` cubre el escritorio virtual. `maxWidth: 0` desactiva el reescalado (`crates/jump-core/src/controller.rs`, `encode.rs`).

La imagen se adjunta al resultado MCP (base64 JPEG). En `jump agent` se reenvía a `POST {OPENCODE_BASE_URL}/chat/completions` y se guarda en `.jump/runs/run-*/`. Gestores de contraseñas, chats, documentos y otras apps visibles viajan con la captura.

El overlay queda fuera de la imagen, así que el modelo no ve el indicador de «alguien controla tu PC». El usuario sí lo ve, salvo que `JUMP_OVERLAY=0`.

### 8. Media — teclas que quedan pulsadas

`keyDown` envía `SendInput` de pulsación y no hay `Drop` que suelte modificadores al acabar `run_script` (`crates/jump-codemode/src/lib.rs`, `crates/jump-core/src/input.rs`). Un script que haga `keyDown("ctrl")` o `keyDown("win")` y termine por timeout, error o `return` deja la tecla abajo. Lo que el usuario escriba después queda alterado (atajos accidentales, combinaciones con Win).

`click` y `drag` sí intentan soltar el botón y los modificadores de esa operación si la llamada termina. Un proceso matado a mitad de un drag puede dejar el botón del ratón abajo; eso es del sistema, no del sandbox.

### 9. Media — el timeout no cubre el trabajo nativo

El interruptor de QuickJS (`set_interrupt_handler`) solo corre mientras hay bytecode. `host_call` mira el deadline al **entrar** en la llamada. Dentro de la llamada, captura DXGI/GDI, `IUIAutomation::FindAll`, `ShellExecuteEx` y el portapapeles no consultan `stop_check`.

`wait`, `waitForWindow` y `waitForChange` sí lo consultan. Un `FindAll` sobre una ventana pesada o un `ShellExecute` colgado puede superar el timeout declarado (hasta 600 s si el cliente lo pide, y más si la llamada nativa no vuelve).

### 10. Media — tamaño de `execute`

`ExecuteReq.code` no tiene longitud máxima propia (`crates/jump-mcp/src/main.rs`). rmcp 3.16 descarta líneas stdio por encima de 16 MB (`DEFAULT_MAX_LINE_LENGTH`). Un script de varios megabytes se materializa como `String` en Rust antes de entrar en el límite de 128 MB de QuickJS. Es denegación de servicio local del proceso MCP, no un escape.

### 11. Media — `jump.type` destruye el portapapeles

El método por defecto (`auto` sin `delayMs`, y `paste`) escribe el texto en el portapapeles y envía Ctrl+V (`crates/jump-core/src/input.rs`). `restoreClipboard` vale `false` si no se pasa. El contenido previo se pierde. Si otra app pega justo después, puede pegar el texto del agente. Está documentado en `help.md`; el default sigue siendo el comportamiento inseguro para datos sensibles.

### 12. Media — overlay falsificable u ocultable

`apply_source_from_client_info` toma `clientInfo.name` (o `title`) del cliente MCP y lo pinta en pantalla (`crates/jump-mcp/src/main.rs`). `friendly_source_name` (`crates/jump-core/src/overlay.rs`) mapea por subcadena: cualquier nombre que contenga `claude`, `cursor`, `codex`, `opencode`, etc. se muestra como esa marca. Si no coincide, se muestran hasta 28 caracteres del nombre crudo.

Un cliente MCP malicioso puede etiquetar el control como «Claude» o «Windows Update». `JUMP_OVERLAY=0` / `false` / `off` / `no` desactiva el indicador por completo. El usuario deja de tener señal visual de que un agente está actuando.

### 13. Media — destino y secreto del harness de agente

`AgentConfig::from_env` (`crates/jump-agent/src/lib.rs`):

- usa `OPENCODE_BASE_URL` tal cual, con default `https://opencode.ai/inference/go/openai/v1`;
- no exige esquema `https` ni un host concreto;
- busca `.env` desde el cwd hacia arriba, hasta 8 niveles, y **el archivo gana sobre las variables de entorno**.

Un `.env` plantado en un directorio padre, o una URL `http://` / host distinto, hace que la API key y las capturas salgan de la máquina. Reqwest no fija certificado más allá del almacén del sistema.

Esto no afecta a `jump mcp` si nadie llama a `jump agent` / `models` / `doctor`.

### 14. Media — secretos en artefactos locales

`jump agent` escribe `.jump/runs/run-*/run.json` con la tarea, el JavaScript ejecutado y un preview de 600 caracteres de cada resultado. Con `JUMP_AGENT_DEBUG` también guarda `request-stepN.json`, que incluye las capturas en base64. `.gitignore` ignora `/.jump/`, así que no entra en git; el disco sí los conserva en claro. Un `type` o un `clipboard.read` dentro del script puede quedar en `run.json`.

`jump doctor` guarda `.jump/doctor.jpg` (captura del monitor primario). `jump repl` guarda JPEG/PNG en `.jump/repl`.

### 15. Baja — `powershell.exe` por PATH

`scan_uwp_apps` lanza `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command <script fijo>` (`crates/jump-core/src/apps.rs`). El script no incluye entrada del usuario. Si `PATH` está manipulado en el entorno del proceso, se ejecutaría otro binario con ese nombre. El flag `Bypass` solo aplica a ese script fijo.

### 16. Baja — dimensiones JPEG y capturas enormes

`encode_jpeg` pasa ancho y alto a `jpeg_encoder` como `u16` (`crates/jump-core/src/encode.rs`). Con `maxWidth: 0` y un escritorio virtual mayor de 65535 px en un eje, el valor se truncaría. Poco probable en hardware actual.

No hay tope de píxeles antes de asignar el búfer BGRA/RGB. `monitor: "all"` en varios monitores 4K asigna un frame grande por captura (como máximo 8 adjuntas por `execute`, pero cada una se codifica por completo).

### 17. Baja — flujos sin límite de tamaño

`flows.save` escribe el código entero. `flows.list` lee cada `.js` del directorio solo para contar caracteres y extraer `// @description:`. Un `.js` enorme plantado en el directorio degrada o agota memoria del proceso en `list` o `read`. `flows.run` lo evalúa además dentro del heap de 128 MB.

## Concurrencia

`execute` corre en `spawn_blocking`, pero no hay un mutex global de input. DXGI, el portapapeles y el snapshot UIA tienen locks propios; ratón, teclado y `ShellExecute` no. Si el cliente MCP envía dos `execute` a la vez, las dos llamadas pueden inyectar input en paralelo. rmcp atiende peticiones de forma concurrente en el runtime de Tokio. El efecto práctico es carreras de cursor y teclado, no un escape de sandbox.

## Superficie que no es el MCP

| Comando | Red | Secretos | Escritorio |
|---|---|---|---|
| `jump mcp` | No | No usa `.env` | Sí, vía `execute` |
| `jump repl` | No | No | Sí; guarda imágenes en `.jump/repl` |
| `jump agent` | Sí, al `OPENCODE_BASE_URL` | Bearer en cada POST | Sí, y reenvía capturas |
| `jump doctor` | Solo si hay API key | No imprime la clave | Captura y la guarda; cuenta caracteres del portapapeles |
| `jump models` | Sí | Bearer | No |
| `jump apps` / `jump bench` | No | No | `bench` captura y puede lanzar scripts de espera; no lanza apps |

## Verificación realizada

Sobre `target\release\jump.exe repl` (21 dic 2026):

```text
{"std":"undefined","os":"undefined","scriptArgs":"undefined","process":"undefined",
 "require":"undefined","fetch":"undefined","jumpFrozen":true,"host":"undefined",
 "evalType":"function","FunctionType":"function"}
import('std') -> blocked: could not load module 'std'
flows.read('../secret' | '..\\secret' | 'foo/bar' | 'C:/Windows/notepad' | '.hidden') -> reject
```

`eval` y `Function` existen. Siguen dentro de QuickJS: no añaden filesystem ni red. `flows.run` depende de `Function` a propósito.

No se intentó un `launch` real, ni se leyó el portapapeles, ni se modificó la caché de apps.

## Conclusión

No aparece un escape clásico de sandbox: no hay lectura arbitraria de disco desde JavaScript, no hay red desde QuickJS y el path traversal de flujos está bloqueado. El problema es de **autorización**. El MCP entrega computer use completo a cualquier código que el cliente mande a `execute`, y confía en una caché, unos flujos y un `clientInfo` que otro proceso local o un modelo inyectado pueden influir.

El riesgo es alto en la sesión real del usuario, sobre todo con secretos en pantalla o en el portapapeles, y más alto si `jump.exe` se ejecuta elevado sobre archivos escribibles por integridad media.

## Mitigaciones posibles (no aplicadas)

Orden sugerido, de mayor a menor efecto:

1. Política de `launch`: allowlist de ejecutables / AUMID, rechazar URL, UNC, `shell:` arbitrario y handlers de protocolo salvo una lista corta. Tratar el teclado `Win+R` / `cmd` como la misma clase de acción.
2. No devolver `ValuePattern` de controles con `IsPassword`, ni valores cuyo nombre parezca secreto, salvo un flag explícito.
3. `clipboard.read` desactivado por defecto, o solo metadatos (longitud, si hay texto). `restoreClipboard: true` por defecto en `type`.
4. Confirmar acciones destructivas (lanzar, escribir, atajos de sistema) o un modo de solo inspección (`screenshot` / `uia.tree` / `windows` / `state`).
5. Caché de apps: no lanzar destinos que no se acaben de resolver desde el Menú Inicio, o firmar/ACL la caché y no leerla cuando el proceso está elevado.
6. Flujos: directorio fijo bajo el perfil del usuario, ACL, límite de tamaño, y no ejecutarlos si el archivo no lo escribió este proceso. No elevar `jump` con `JUMP_FLOWS_DIR` o cwd escribibles por integridad media.
7. Al salir de `run_script` (éxito, error o timeout), soltar modificadores y botones que este script haya pulsado.
8. Comprobar el deadline dentro de captura, UIA y esperas nativas; tope de píxeles y de bytes de `code`.
9. Overlay: no mapear por subcadena; mostrar el nombre crudo y un identificador fijo de JUPM. No tratar `JUMP_OVERLAY=0` como algo invisible para el usuario sin un aviso en stderr.
10. `OPENCODE_BASE_URL`: exigir `https` y, si se quiere, un host permitido. No subir más de un nivel al buscar `.env`, o buscar solo junto al binario / al cwd explícito. No escribir cuerpos con imágenes cuando `JUMP_AGENT_DEBUG` no está pensado para secretos; recortar secretos de `run.json`.
11. No exponer HTTP sin autenticación local fuerte (el plan ya lo deja para después; conviene que llegue con auth desde el primer commit).

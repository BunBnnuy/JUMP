![JUMP · Windows MCP](docs/assets/banner.png)

# JUMP · Control de escritorio para Windows

<img src="docs/assets/jump.png" align="right" width="112" alt="Mascota de JUMP, una computadora con orejas de conejo">

JUMP conecta un agente con tu sesión de Windows mediante MCP. En una sola llamada puede abrir una aplicación, esperar a que aparezca una ventana, consultar sus controles y comprobar el resultado. El agente decide qué hacer y JUMP ejecuta las acciones localmente.

**MVP funcional** · Windows 10/11 x64 · Rust · QuickJS · MCP por stdio

[Instalación](#instalación) · [API de JavaScript](crates/jump-codemode/src/help.md) · [Guía técnica](docs/GUIA.md) · [Plan de trabajo](#plan-de-trabajo)

## Instalación

Necesitas una sesión interactiva de Windows, Rust estable con el toolchain MSVC y Visual Studio Build Tools con C++.

```powershell
git clone https://github.com/BunBnnuy/JUMP.git
cd JUMP
cargo build --release --locked -p jump-mcp
(Resolve-Path .\target\release\jump.exe).Path
```

Configura tu cliente MCP para lanzar el ejecutable con el argumento `mcp`. Sustituye la ruta de ejemplo por la que devolvió PowerShell. **El servidor MCP funciona sin archivo .env y sin clave de OpenCode.**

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

La [guía de configuración](docs/GUIA.md#usar-como-servidor-mcp) incluye los formatos de OpenCode, Claude Desktop y Codex.

## Primera consulta

Pide al agente que use `help` para consultar la API y después `execute` para contar las ventanas visibles. Este ejemplo devuelve el total sin compartir sus títulos ni pedir una captura.

```js
const ventanas = await jump.windows();
return { total: ventanas.length };
```

Con CodeMode, el agente combina llamadas a `jump.*` en JavaScript. Cada ejecución tiene un límite predeterminado de 30 segundos, 128 MiB de memoria para QuickJS y hasta 8 capturas adjuntas.

## Qué funciona hoy

| Área | Capacidades disponibles |
| --- | --- |
| Aplicaciones | Buscar y abrir programas, localizar ventanas, enfocar y esperar cambios. |
| Accesibilidad | Consultar el árbol de Windows UI Automation, localizar controles, rellenar campos y verificar valores. |
| Entrada | Usar teclado, ratón, arrastre, desplazamiento y portapapeles. |
| Pantalla | Capturar monitores, ventanas o regiones con DXGI y respaldo GDI. Devolver imágenes al cliente MCP. |
| Automatización | Combinar condiciones y esperas, guardar flujos JavaScript parametrizados y volver a ejecutarlos. |
| Visibilidad | Mostrar en pantalla la actividad del agente y las acciones recientes. |

> [!WARNING]
> JUMP controla un escritorio real. El aislamiento de QuickJS limita el intérprete, pero las funciones autorizadas por el servidor actual permiten abrir programas, escribir y leer información de la sesión. Usa un cliente de confianza y empieza con una cuenta estándar en un entorno de prueba. Las capturas que recibe el cliente pueden llegar a su proveedor de IA.

## Plan de trabajo

Las siguientes funciones están propuestas y todavía no forman parte de las garantías del MVP.

- [ ] **Base de ejecución.** Tratar cada llamada a `execute` como un lote con estado, límites, cancelación y limpieza de recursos.
- [ ] **Permisos y confianza.** Heredar permisos mediante integraciones confiables del cliente, ofrecer perfiles locales y validar cachés y flujos externos, especialmente si JUMP se ejecuta elevado.
- [ ] **Privacidad.** Capturar solo cuando el agente lo solicite y liberar las imágenes locales al entregar el lote o cancelarlo. Ocultar valores protegidos de UIA, permitir su escritura y restaurar el portapapeles después de un pegado auxiliar sin pisar cambios del usuario.
- [ ] **Concurrencia.** Coordinar una cola por escritorio entre agentes e instancias de JUMP.
- [ ] **Prioridad humana.** Pausar cuando el usuario tome el teclado o el ratón. Conservar el progreso en memoria y validar la ventana antes de seguir con **Continuar**. Si una acción quedó en estado incierto, pedir una reevaluación antes de repetirla.
- [ ] **Emergencia.** Cancelar el lote y la cola, liberar teclas y botones y suspender el control hasta la reactivación manual.
- [ ] **Controles en pantalla.** Mostrar estado, permisos y acciones sin exponer el texto escrito. Añadir controles de pausa, continuación y emergencia.
- [ ] **Validación.** Comprobar compatibilidad de scripts, varias instancias, interrupciones, privacidad, rendimiento y configuraciones multimonitor.

El desarrollo se centra en el servidor MCP. Los comandos auxiliares de pruebas con modelos externos son independientes y no se necesitan para usar el servidor.

## Documentación

- [Guía técnica y comandos auxiliares](docs/GUIA.md)
- [Referencia de la API de CodeMode](crates/jump-codemode/src/help.md)
- [Auditoría de seguridad del MVP](docs/AUDITORIA-SEGURIDAD.md)
- [Plan técnico original](docs/PLAN.md) · Antecedentes del proyecto. El alcance vigente se resume en este README.

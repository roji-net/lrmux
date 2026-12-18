<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# lrmux — Escenarios de ataque reales y precondiciones mínimas

**Anexo del informe:** `documents/reports/cyberseguridad-2026-12-02-lrmux.md`
**Objetivo:** `roji-net/lrmux` @ `73fd590` (v0.2.0)
**Fecha:** 2026-12-02
**Tipo:** análisis de superficie de ataque y validación en laboratorio.

> ## ⚠️ Uso autorizado únicamente
>
> Este documento describe **cómo se explotarían** los hallazgos del informe para que el autor pueda **verificarlos y corregirlos**. Ejecutar cualquiera de estas técnicas contra un sistema que no sea propio, o sin **autorización escrita** del responsable, es ilegal y queda fuera del alcance de esta auditoría.
>
> - No se ejecutó ninguna de estas técnicas durante la auditoría (fue estática).
> - No se incluyen herramientas automatizadas, evasión, persistencia, movimiento lateral ni explotación masiva.
> - Los PoC son **mínimos**: el request más chico que demuestra el problema, no un payload armado.
> - Validar siempre en una máquina de laboratorio aislada.

---

## 1. Cómo leer este documento

Cada escenario responde cuatro preguntas:

1. **¿Qué logra el atacante?** (impacto)
2. **¿Qué necesita como mínimo?** (precondiciones reales, no teóricas)
3. **¿Cuál es la técnica?** (secuencia conceptual)
4. **¿Cómo se detecta y se corrige?** (para el defensor)

La notación `[u32 LE len][u8 tag][payload]` es el framing del protocolo binario de lrmux. Todos los frames van sobre Unix, TCP o WS indistintamente (el WS transporta los mismos bytes en mensajes binarios).

**Recordatorio de defaults:** TCP, WebSocket y discovery están **apagados** por defecto (`tcp_listen = ""`, `ws_listen = ""`, `discovery = false`). Los ataques de red requieren que el operador haya habilitado esas features. El socket Unix queda protegido por permisos `0700` del directorio y solo lo alcanza el mismo UID.

---

## 2. Matriz de precondiciones mínimas

| ID | Ataque | Requiere | NO requiere | Resultado |
|----|--------|----------|-------------|-----------|
| **AT-01** | Apagado remoto (`KillServer`) | listener TCP/WS alcanzable | PSK, `Identify`, usuario local | Servidor apagado + `SIGHUP` a todos los PTY |
| **AT-02** | Attach no autenticado (RCE) | listener TCP/WS **no-loopback** + `psk` vacía | credenciales | Shell interactivo como el usuario del servidor |
| **AT-03** | Robo de PSK vía peer poll | rol `directory`/`manager`/`accept_registrations` + UDP alcanzable + PSK configurada | credenciales | PSK de la malla |
| **AT-04** | MITM de cliente | posición de red (on-path) + cliente que conecta por TCP | PSK | Intercepción + PSK |
| **AT-05** | DoS por frame gigante | listener alcanzable | auth (16 MiB) / auth (4 GiB) | OOM / caída |
| **AT-06** | DoS por handshake lento | listener alcanzable | auth | Congelamiento del event loop |
| **AT-07** | CSWSH desde navegador | `ws_listen` + víctima con navegador | `Origin`, credenciales | Kill / enum / attach |
| **AT-08** | Relay abierto / SSRF | `manager` o `peers.relay` + auth (o PSK vacía) | — | Pivote TCP a la red interna |
| **AT-09** | Suplantación de peer | rol `directory` + UDP alcanzable | auth | Peer falso “verificado” |
| **AT-10** | Enumeración de sesiones | listener alcanzable | auth | Nombres de sesión + address |
| **AT-11** | PSK en el entorno de un pane | ejecución de código dentro de un pane (o lectura de `/proc`) | — | PSK de la malla |

**Condiciones que anulan casi todos los ataques de red:** bind a `127.0.0.1`/`::1`, PSK fuerte obligatoria, verificación de certificado TLS, tope de frame, handshake no bloqueante, validación de `Origin`, `directory`/`relay` apagados y `LRMUX_PSK` eliminada del entorno.

---

## 3. Escenarios

### AT-01 — Apagado remoto no autenticado (`KillServer`)

**Hallazgo:** C-01 (`server/event_loop.rs:3600`).

**Impacto:** apaga el servidor y manda `SIGHUP` a todos los procesos de todas las sesiones; se pierde el trabajo en curso. Es un DoS remoto con destrucción de estado.

**Requisitos mínimos:**
- El servidor debe tener un listener **TCP o WS** habilitado y alcanzable desde el atacante.
- **No** se necesita PSK, ni `Identify`, ni usuario local.
- El listener no necesita estar en `0.0.0.0`: también aplica a `127.0.0.1` si el atacante ya está en la máquina (o vía CSWSH, AT-07).

**Técnica:**
1. Abrir una conexión TCP al puerto del servidor.
2. Enviar un frame con `len = 1` y `tag = 0x10` (`C_KILL_SERVER`).
3. El servidor lo decodifica en el handshake, **antes** de `tcp_auth_ok`, y el caller interpreta el `ConnectionAborted` como apagado limpio.

**PoC mínimo (5 bytes, laboratorio):**
```bash
printf '\x01\x00\x00\x00\x10' | nc -w 1 127.0.0.1 17280
```

**Detección:** conexión que envía exactamente 5 bytes y cierra; log `KillServer received, shutting down`; caída de todos los PTY con `SIGHUP`.

**Remediación:** exigir `Identify` + `tcp_auth_ok` antes de cualquier mensaje de control; usar un sentinel distinto de `ConnectionAborted` para el apagado.

---

### AT-02 — Attach no autenticado / RCE

**Hallazgo:** A-03 (`server/event_loop.rs:3272`).

**Impacto:** el atacante obtiene una sesión interactiva (shell) como el usuario que corre lrmux, puede leer/escribir archivos, lanzar comandos y abrir nuevas ventanas.

**Requisitos mínimos:**
- Listener TCP/WS en una interfaz **no-loopback** (p. ej. `--tcp 0.0.0.0:17280` o `tcp_listen = "auto"`).
- `psk` **vacía** (default).
- Alcanzabilidad de red al puerto.

**Técnica:**
1. Conectar al puerto.
2. Enviar `Identify` con `auth_token` vacío (el servidor acepta porque `tcp_auth_ok` devuelve `true` cuando la PSK requerida está vacía).
3. Recibir `IdentifyAck` + snapshot y empezar a enviar input de pane; o abrir una ventana nueva con un comando.

**PoC mínimo:** el propio cliente de lrmux, que no es un exploit sino el uso legítimo del protocolo:
```bash
lrmux --tcp 192.168.1.10:17280
```

**Detección:** conexiones TCP/WS desde direcciones no esperadas; `Identify` con token vacío; comandos ejecutados en panes nuevos sin acción del usuario.

**Remediación:** fail-closed: rechazar bind no-loopback sin PSK, o autogenerar y mostrar una PSK; warning bloqueante al arrancar.

---

### AT-03 — Robo de PSK vía poll de peers

**Hallazgos:** A-02 (`peers.rs:309`) + A-01 (`ipc/tls.rs:166`).

**Impacto:** el atacante obtiene la PSK compartida de la malla y puede autenticarse contra cualquier nodo que la use.

**Requisitos mínimos:**
- El nodo víctima debe tener rol `directory`, `manager` o `accept_registrations` (habilita el peer cache y el poll).
- El atacante debe poder enviar un paquete **UDP** al puerto de discovery (no hace falta spoofing: la dirección del peer sale del origen del datagrama).
- La víctima debe tener una PSK configurada (si está vacía, no hay nada que robar, pero ya aplica AT-02).
- El cliente TLS de la víctima no valida el certificado (A-01), así que el atacante puede presentar uno autofirmado.

**Técnica:**
1. El atacante envía un `Announce` UDP v2 con un `server_id` cualquiera (o el de un peer real) y `tcp_port` apuntando a un listener propio.
2. El manager lo inserta en el cache con `poll_at = now`.
3. En el siguiente ciclo, `poll_peer` conecta al atacante y envía `Identify` con `auth_token = effective_psk()`.
4. El atacante registra el frame y se queda con la PSK.

**PoC mínimo:** en laboratorio, un listener TCP/TLS propio que imprima el primer frame recibido, y un `Announce` v2 dirigido al puerto UDP del manager. El layout del Announce está en `docs/MESH.md` §4.1 (`LRMX` | ver=2 | type=2 | server_id[16] | flags | tcp_port u16 LE | name | version | fingerprint`).

**Detección:** peers nuevos que aparecen y se pollean inmediatamente; conexiones salientes a direcciones que nunca se configuraron; fingerprint distinto al anunciado; `peer ... verified` en el log seguido de tráfico inusual.

**Remediación:** no enviar la PSK a peers no verificados; validar fingerprint/TLS antes de `Identify`; autenticar los Announces (firma con PSK o `Register` autenticado) antes de pollear; `directory` apagado por defecto.

---

### AT-04 — MITM de cliente TLS

**Hallazgo:** A-01 (`ipc/tls.rs:166`).

**Impacto:** intercepción de todo el tráfico de la sesión y captura de la PSK (que viaja dentro del TLS).

**Requisitos mínimos:**
- Posición **on-path** entre cliente y servidor (misma LAN con ARP spoofing, DNS/proxy controlado, Wi-Fi malicioso, etc.). **Este documento no cubre cómo obtener esa posición.**
- El cliente debe conectar por TCP y el servidor presentar TLS (default `tls = auto`).
- No se requiere PSK ni certificado válido: el cliente acepta cualquiera.

**Técnica:**
1. El atacante se interpone y presenta su propio certificado autofirmado.
2. El cliente completa el handshake TLS (no verifica nada).
3. El cliente envía `Identify` con la PSK; el atacante la lee.
4. Opcional: relayar hacia el servidor real para que la sesión parezca normal.

**PoC mínimo:** un servidor TLS de laboratorio con certificado autofirmado (`openssl s_server -accept 17280 -cert rogue.crt -key rogue.key`) y un cliente lrmux apuntando a él; el primer frame contiene la PSK.

**Detección:** fingerprint del servidor distinto al histórico; certificados autofirmados; sesiones que se reconnectan de forma anómala; `peer` con fingerprint cambiado.

**Remediación:** validar el certificado y pinnear el fingerprint (TOFU real); fallar cerrado si no se puede verificar.

---

### AT-05 — DoS por frame gigante

**Hallazgo:** D-01 (`proto/mod.rs:1214`).

**Impacto:** el servidor reserva hasta 4 GiB por frame; con varias conexiones, OOM y caída de todas las sesiones.

**Requisitos mínimos:**
- Listener alcanzable.
- Pre-auth: el primer frame está limitado a ~16 MiB por el sniff (`sniffed[3] == 0`).
- Post-auth (o frames posteriores de una conexión ya aceptada): hasta 4 GiB.
- No requiere PSK en el caso pre-auth de 16 MiB, ni payload válido.

**Técnica:**
1. Conectar.
2. Enviar un prefijo de longitud `0xFFFFFFFF` y un byte de tag.
3. `read_frame` hace `vec![0u8; len]` antes de validar nada; el proceso intenta asignar ~4 GiB (o ~16 MiB si es el primer frame).
4. Repetir con varias conexiones concurrentes para amplificar.

**PoC mínimo (una conexión, laboratorio):**
```bash
printf '\xff\xff\xff\xff\x01' | nc -w 1 127.0.0.1 17280
```
(El primer frame se recorta a 16 MiB por el sniff; el efecto de 4 GiB se observa en frames posteriores o conexiones autenticadas.)

**Detección:** picos de RSS, `vec![0u8; ...]` en fallos de asignación, conexiones que envían longitudes absurdas.

**Remediación:** `MAX_FRAME` (1–4 MiB) validado antes de reservar; leer con `take(len)`; no duplicar el payload.

---

### AT-06 — DoS por handshake lento

**Hallazgo:** D-02 (`server/event_loop.rs:3495`).

**Impacto:** el event loop es single-threaded y el handshake es síncrono; cada conexión silenciosa lo bloquea hasta ~4 s (2 s de sniff + 2 s de decode). Varias conexiones dejan a todos los clientes y PTY sin servicio.

**Requisitos mínimos:**
- Listener alcanzable.
- No requiere PSK, ni datos válidos, ni mantener la conexión abierta mucho tiempo.

**Técnica:**
1. Abrir una conexión TCP y **no enviar nada**.
2. El servidor queda esperando el sniff hasta 2 s y luego el `Identify` hasta 2 s.
3. Repetir con conexiones concurrentes: el tiempo de bloqueo se multiplica.

**PoC mínimo (una conexión, laboratorio):**
```bash
nc 127.0.0.1 17280
# dejar la conexión abierta sin escribir nada
```

**Detección:** latencia de clientes ya adjuntos que sube en múltiplos de ~4 s; conexiones aceptadas sin bytes; `accept` en el mismo hilo que los PTY.

**Remediación:** handshake en worker/hilo o máquina de estados no bloqueante dentro del `poll`; límite de handshakes concurrentes y deadline global.

---

### AT-07 — CSWSH desde el navegador de la víctima

**Hallazgo:** W-01 (`ipc/ws.rs:23`), agravado por C-01/A-03.

**Impacto:** una página web maliciosa abierta por el usuario puede hablar con `ws://127.0.0.1:17282` (si `ws_listen` está habilitado) y apagar el servidor, enumerar sesiones o, sin PSK, adjuntarse y ejecutar comandos. El bind a loopback no protege: el navegador también está en loopback.

**Requisitos mínimos:**
- `ws_listen` habilitado (p. ej. `127.0.0.1:17282`).
- La víctima debe visitar la página maliciosa con un navegador que permita WebSocket a loopback (la mayoría lo hace).
- El servidor no valida `Origin`.
- Para attach: PSK vacía. Para kill/enum: no hace falta PSK.

**Técnica:**
1. La página abre `new WebSocket('ws://127.0.0.1:17282')`.
2. Envía frames binarios con el mismo framing que TCP.
3. Para kill: `[len=1][0x10]`. Para enum: `[len=1][0x0d]`. Para attach: `Identify` con token vacío.

**PoC mínimo (página de laboratorio propia):**
```js
const ws = new WebSocket("ws://127.0.0.1:17282");
ws.onopen = () => ws.send(new Uint8Array([0x01,0x00,0x00,0x00,0x10])); // KillServer
```

**Detección:** handshakes WS con `Origin` ausente o de un sitio no esperado; frames de 5 bytes; actividad en el servidor sin interacción del usuario.

**Remediación:** validar `Origin` contra allowlist o exigir un token de sesión en la URL; no confiar en el bind loopback.

---

### AT-08 — Relay abierto / SSRF

**Hallazgo:** N-01 (`server/event_loop.rs:1687`).

**Impacto:** un nodo `manager` (o con `peers.relay = true`) actúa como proxy TCP hacia direcciones arbitrarias de la red interna; sirve para pivotar y alcanzar servicios no expuestos.

**Requisitos mínimos:**
- El nodo debe ser `manager` o tener `peers.relay = true`.
- El atacante debe superar el `Identify`; si la PSK está vacía (default), no necesita credenciales.
- El destino no debe ser un listener del propio nodo (solo eso se bloquea).

**Técnica:**
1. `Identify` (con PSK si existe, o vacía).
2. Enviar `RelayOpen { addr: "<ip-interna>:<puerto>" }`.
3. Tras `RelayAck { ok: true }`, el socket se convierte en un pipe crudo hacia el destino.
4. Hablar el protocolo del servicio interno a través del pipe.

**PoC mínimo:** en laboratorio, `RelayOpen` hacia un servicio de prueba (`127.0.0.1:22`, un HTTP interno, etc.) y comprobar que el pipe transporta bytes. No se incluye un cliente listo para usar; el mensaje está definido en `src/proto/mod.rs` (`ClientMsg::RelayOpen`).

**Detección:** relays a destinos que no son peers conocidos; conexiones salientes desde el manager; `RelayAck ok` en logs.

**Remediación:** exigir PSK no vacía para relay, incluso en manager; allowlist de destinos (solo peers verificados); rate limit y logging.

---

### AT-09 — Suplantación de peer / envenenamiento del cache

**Hallazgo:** N-02 (`peers.rs:223`, `event_loop.rs:650`), documentación en `docs/MESH.md` §3.2.

**Impacto:** un peer falso aparece como “verificado”, sirve listas de sesiones/relays falsos y, combinado con AT-03, captura la PSK. El TOFU que promete la documentación no se aplica (fingerprint vacío + TLS sin verificar).

**Requisitos mínimos:**
- Rol `directory` habilitado.
- UDP alcanzable para enviar un `Announce`.
- No requiere autenticación.

**Técnica:**
1. Enviar un `Announce` v2 con el `server_id` de un peer legítimo (o uno nuevo) y la dirección del atacante.
2. Si el atacante llega primero, su dirección queda como `addrs[0]` y es la que se pollea.
3. El manager marca el peer como `Verified` sin verificar fingerprint ni certificado.

**PoC mínimo:** un `Announce` v2 de laboratorio dirigido al puerto UDP del manager; observar que el peer aparece en `ListPeers`/`ls` con la dirección del atacante.

**Detección:** dos peers con el mismo `server_id` y distinta dirección; fingerprint cambiado o vacío; `verified` sin handshake TLS verificable.

**Remediación:** fingerprint real extraído del handshake y comparado con el anunciado (TOFU); no permitir que un Announce cambie la identidad de un peer verificado; autenticar el registro.

---

### AT-10 — Enumeración de sesiones pre-auth

**Hallazgo:** I-01 (`server/event_loop.rs:3590`).

**Impacto:** divulgación de nombres de sesión y address del servidor; insumo para planificar AT-01/AT-02.

**Requisitos mínimos:**
- Listener alcanzable.
- Sin autenticación.

**Técnica:**
1. Conectar.
2. Enviar `ListSessions` (`len = 1`, `tag = 0x0d`).
3. Leer la respuesta `SessionList`.

**PoC mínimo:**
```bash
printf '\x01\x00\x00\x00\x0d' | nc -w 1 127.0.0.1 17280
```

**Detección:** frames `ListSessions` desde direcciones no esperadas; enumeración repetida.

**Remediación:** autenticar `ListSessions` o devolver una lista vacía/constante hasta la PSK.

---

### AT-11 — PSK en el entorno de un pane

**Hallazgo:** C-03 (`pty/mod.rs:32`, `config/mod.rs:394`).

**Impacto:** cualquier proceso que corra dentro de un pane (una CLI de IA, un script, una dependencia comprometida) puede leer la PSK de la malla y exfiltrarla.

**Requisitos mínimos:**
- El servidor se inició con `LRMUX_PSK` en el entorno (o lo heredó).
- El atacante tiene ejecución de código en un pane, o puede leer `/proc/<pid>/environ` del servidor (mismo usuario/root).

**Técnica:**
1. Dentro de un pane, leer el entorno.
2. Extraer `LRMUX_PSK`.
3. Usarla para autenticarse contra otros nodos de la malla.

**PoC mínimo (dentro de un pane de laboratorio):**
```bash
tr '\0' '\n' < /proc/self/environ | grep '^LRMUX_PSK='
```

**Detección:** procesos que leen `/proc/*/environ`; exfiltración de entorno; conexiones salientes con la PSK.

**Remediación:** eliminar `LRMUX_PSK` del entorno tras leerlo (como se hace con `LRMUX_INIT_*`); pasar el secreto por fd/agent; no usar `LRMUX_PSK` en servidores de larga vida.

---

## 4. Ataques que NO son prácticos (y por qué)

| Intento | Por qué no es práctico |
|---|---|
| Fuerza bruta de la PSK binaria | PSK de ~160 bits desde `/dev/urandom`; inviable. Solo sería real con una PSK débil elegida a mano (y aun así, C-02 da una fuga de timing teórica, no práctica sobre red) |
| Fuerza bruta del protocolo ASCII | Sin rate limit, pero misma entropía; solo útil contra PSK débiles |
| Inyección SQL / template / deserialización | No hay SQL, templates ni deserialización de datos no confiables en el código |
| Path traversal en escrituras | Las escrituras (`capture`, `state`, logs) usan rutas del usuario local o directorios `0700`; no hay una ruta controlada por un cliente remoto hacia un archivo arbitrario |
| Escape de la jaula del pane | Un pane ya es ejecución de comandos por diseño; no hay una frontera adicional que romper |

---

## 5. Checklist de validación en laboratorio

Para cada escenario, registrar: fecha/hora, versión (`lrmux --version`), configuración exacta (`config.toml`), comando ejecutado, resultado observado y evidencia (log, captura, RSS). Validar **primero** en una VM aislada sin datos reales.

| # | Validar | Cómo se confirma el fix |
|---|---|---|
| AT-01 | Kill pre-auth | Tras el fix, el frame `0x10` sin `Identify` devuelve `authentication failed` y el servidor sigue vivo |
| AT-02 | Attach sin PSK | El servidor se niega a arrancar con bind no-loopback sin PSK, o rechaza el attach |
| AT-03 | Robo de PSK | El manager no pollea Announces no autenticados; no hay `Identify` saliente con PSK a direcciones no verificadas |
| AT-04 | MITM | El cliente aborta ante un certificado no pinneado |
| AT-05 | Frame gigante | El servidor rechaza `len > MAX_FRAME` sin asignar memoria |
| AT-06 | Handshake lento | Un cliente silencioso no bloquea a los demás |
| AT-07 | CSWSH | El WS rechaza `Origin` no permitido |
| AT-08 | Relay | `RelayOpen` exige PSK y destino en allowlist |
| AT-09 | Peer spoof | Un `server_id` duplicado se marca como conflicto y no se pollea |
| AT-10 | Enum | `ListSessions` pre-auth devuelve vacío o exige PSK |
| AT-11 | PSK en pane | `env` dentro del pane no muestra `LRMUX_PSK` |

---

## 6. Nota final

Estos escenarios existen porque el **modo remoto** de lrmux mezcla dos decisiones que, juntas, son peligrosas: autenticación **opt-in** y verificación de transporte **desactivada**. Ninguna de las dos es un bug aislado; son supuestos de diseño. La forma más rápida de bajar el riesgo global no es parchear cada síntoma, sino invertir esos dos supuestos:

1. **Fail-closed**: sin PSK no hay listener de red.
2. **Verificar el transporte**: el fingerprint se valida, no se decora.

Con esas dos reglas, AT-01 a AT-10 dejan de ser alcanzables por un atacante de red sin credenciales, y el resto queda acotado a errores locales o a configuraciones explícitamente inseguras.

<!-- Anexo defensivo. No se ejecutó ninguna técnica. Solo para sistemas propios o con autorización escrita. -->

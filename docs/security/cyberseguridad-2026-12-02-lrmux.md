<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# Auditoría de seguridad — lrmux

**Objetivo:** `https://github.com/roji-net/lrmux` (commit `73fd590`, v0.2.0)
**Fecha:** 2026-12-02
**Modalidad:** revisión estática de código (caja blanca), sin ejecución del binario ni pruebas contra objetivos vivos.
**Metodología:** `owasp-audit`, `crypto-audit`, `dependency-audit`, `secrets-audit`, `api-audit` (catálogo `cyberseguridad-catalog`).
**Alcance:** todo `src/` (~31.900 líneas Rust), `web/`, `Cargo.toml`/`Cargo.lock`, `.github/workflows/`, `docs/`, `scripts/`.
**Autorización:** el solicitante proveyó el repositorio público para su análisis. No se ejecutaron acciones ofensivas contra terceros.

---

## 1. Resumen ejecutivo

lrmux es un multiplexor de terminal (estilo tmux/byobu) escrito en Rust, con un único binario que hace de cliente y de servidor. El servidor es dueño de los PTY, la grilla y el scrollback; los clientes se conectan por socket Unix y, opcionalmente, por TCP, WebSocket y descubrimiento UDP. El diseño es deliberadamente "passthrough": solo intercepta el prefijo (`Ctrl-A`), pensado para no chocar con CLIs de IA y editores.

**Veredicto:** el modo local (socket Unix, sin red) tiene una postura razonable: socket en directorio `0700`, `umask 077`, sin secretos hardcodeados y con permisos correctos en la configuración. **El riesgo se concentra en el modo remoto**, que es una feature de primera clase y está documentada: al habilitar TCP/WS aparecen problemas de autenticación y disponibilidad de severidad alta, y una **falla crítica de autenticación** que permite apagar el servidor sin credenciales.

- Total de hallazgos: **21**
- Críticos: **1** | Altos: **5** | Medios: **6** | Bajos: **9**
- Dependencias: 99 paquetes escaneados contra OSV; `rustls 0.23.45` afectado por 4 advisories (fix en `0.23.46`), uno de ellos plausiblemente alcanzable.

> **Precondición general del riesgo remoto:** los listeners TCP/WS y el discovery están **apagados por defecto**. Los hallazgos marcados "(remoto)" solo aplican cuando el operador habilita esas features (`--tcp`, `--ws`, `tcp_listen`, `ws_listen`, `discovery`, `manager`/`directory`). Esto no los hace teóricos: son exactamente los modos que el README promueve para uso entre máquinas.

---

## 2. Qué hace lrmux (resumen funcional)

- **Modelo cliente–servidor**: el servidor mantiene sesiones → ventanas → paneles (PTY + grilla + scrollback). Los clientes renderizan una copia local y relayan input.
- **Transportes**: socket Unix en `/tmp/lrmux-<UID>/<server>` (principal); TCP opcional con TLS + PSK; WebSocket opcional para un cliente web; descubrimiento UDP (broadcast/unicast) para inventario LAN.
- **UI**: barra de estado, copy mode, selector de sesiones, control mode de iTerm2 (`-CC`), splits/layouts, truecolor, scrollback nativo.
- **Red**: `tls = auto` (TLS obligatorio salvo `safe_networks`), PSK para autenticar Identify, fingerprint de certificado anunciado por discovery, roles de "manager"/"directory" para mesh, y `RelayOpen` para tunelizar TCP entre nodos.
- **Extras**: `capture-pane` (ascii/ansi/html/markdown), cliente web en `web/` (mismo protocolo binario sobre WS), PSK generable con `lrmux psk generate` (~160 bits desde `/dev/urandom`).

**Superficie de ataque:** socket Unix (frontera de usuario), listener TCP (frontera de red), listener WS (frontera de navegador), discovery UDP (no autenticado), y el protocolo binario propio (framing `[u32 LE len][u8 tag][payload]`).

---

## 3. Hallazgos

### Tabla resumen

| ID | Sev. | Título | CWE | Ubicación |
|----|------|--------|-----|-----------|
| C-01 | **Crítica** | `KillServer` sin autenticar (remoto) | CWE-306 | `server/event_loop.rs:3600`, `:3155` |
| A-01 | **Alta** | Cliente TLS acepta cualquier certificado | CWE-295 | `ipc/tls.rs:166` |
| A-02 | **Alta** | Exfiltración de PSK al pollear peers | CWE-522, CWE-441 | `peers.rs:309`, `server/event_loop.rs:626` |
| A-03 | **Alta** | TCP/WS no-loopback sin PSK ⇒ attach no autenticado (RCE) | CWE-306, CWE-1188 | `server/event_loop.rs:3272` |
| D-01 | **Alta** | Frame sin tope ⇒ alloc de hasta 4 GiB | CWE-400, CWE-789 | `proto/mod.rs:1214` |
| D-02 | **Alta** | Handshake síncrono bloquea el event loop | CWE-400 | `server/event_loop.rs:3495` |
| W-01 | Media | WebSocket sin validación de `Origin` (CSWSH) | CWE-1385 | `ipc/ws.rs:23` |
| C-02 | Media | Comparación de PSK no constant-time | CWE-208 | `server/event_loop.rs:3277`, `:3427` |
| N-01 | Media | Relay TCP abierto (manager/relay) | CWE-441, CWE-918 | `server/event_loop.rs:1687` |
| N-02 | Media | Suplantación de peers / TOFU no aplicado | CWE-290, CWE-345 | `peers.rs:223`, `server/event_loop.rs:650` |
| C-03 | Media | PSK heredada por los panes (`LRMUX_PSK`) | CWE-526 | `pty/mod.rs:32`, `config/mod.rs:394` |
| I-01 | Baja | `ListSessions` pre-auth filtra nombres y address | CWE-200 | `server/event_loop.rs:3590` |
| I-02 | Baja | PSK por `--psk` en argv | CWE-214 | README, `cmd/mod.rs` |
| L-01 | Baja | Fallos de autenticación no se registran | CWE-778 | `server/event_loop.rs:3616` |
| L-02 | Baja | Logs/state con permisos por defecto | CWE-732 | `log/mod.rs:60`, `server/state.rs:13` |
| D-03 | Baja | Cliente confía en tamaños enviados por el servidor | CWE-400 | `proto/mod.rs:1716` |
| S-01 | Media | `rustls 0.23.45` con advisories | CWE-1104 | `Cargo.lock` |
| S-02 | Baja | `rustls-pemfile 2.2.0` sin mantenimiento | — | `Cargo.lock` |
| S-03 | Baja | CI con actions por tag + tag interpolado en `run:` | CWE-829, CWE-78 | `.github/workflows/release.yml` |
| S-04 | Baja | Releases sin firma ni procedencia | CWE-345 | `.github/workflows/release.yml` |
| X-01 | Baja | `MESH.md` promete TOFU/relay-auth no implementados | CWE-1059 | `docs/MESH.md` §3.2–3.3 |

---

### C-01 — `KillServer` sin autenticar (Crítica, remoto)

**Archivos:** `src/server/event_loop.rs:3600` (y `:3155`), caller `:2395`; decodificación en `src/proto/mod.rs:1383`.

**Descripción.** El handshake del servidor acepta un mensaje `KillServer` **antes** de ejecutar el chequeo de PSK (`tcp_auth_ok`, línea 3616). El `ConnectionAborted` que devuelve se interpreta en el caller como una orden de apagado limpio:

```rust
// accept_new_client(), event_loop.rs:3600
Ok((ClientMsg::KillServer, _)) => {
    crate::log::info("KillServer received, shutting down");
    return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "KillServer"));
}
```

```rust
// caller, event_loop.rs:2395
Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {
    // KillServer received — shut down gracefully.
    send_announce(...);
    kill_all_children(&sessions);   // SIGHUP a todos los PTY
    state::save_state(...);
    ...
}
```

El frame mínimo es de 5 bytes (`[len=1 LE][0x10]`) y no requiere `Identify` ni PSK. Aplica también al listener WebSocket, porque el mismo `accept_new_client` lo procesa.

**Impacto.** Cualquiera que alcance el puerto TCP/WS puede apagar el servidor y mandar `SIGHUP` a todos los procesos de todas las sesiones, perdiendo trabajo en curso. Es un DoS remoto no autenticado con destrucción de estado. Sobre WS, una página web maliciosa puede dispararlo contra `ws://127.0.0.1:17282` (ver W-01).

**Severidad contextual.** Crítica cuando TCP/WS está habilitado. Con la configuración por defecto (sin listeners de red) solo lo alcanza el mismo usuario por el socket Unix.

**Remediación.**
1. No procesar ningún mensaje de control antes de `Identify` + `tcp_auth_ok`.
2. Exigir PSK (o conexión Unix local) también para `KillServer`; si se quiere conservar `lrmux kill-server -s host:port`, que el cliente envíe `Identify` con la PSK primero.
3. Devolver un sentinel distinto de `ConnectionAborted` (p. ej. un enum `AcceptOutcome::KillServer`) para que un error de red no se confunda con una orden de apagado.

**Verificación (laboratorio).** Con el servidor en `--tcp 127.0.0.1:17280 --psk secreto`, enviar el frame `01 00 00 00 10` por TCP sin `Identify`: el proceso termina y los PTY reciben `SIGHUP`. Tras el fix debe responder `authentication failed` y seguir vivo.

---

### A-01 — Cliente TLS acepta cualquier certificado (Alta)

**Archivo:** `src/ipc/tls.rs:166` (`insecure_client_config`).

**Descripción.** El cliente instala un `ServerCertVerifier` que devuelve `Ok(...)` para cualquier certificado, sin validar cadena, nombre ni fingerprint:

```rust
impl rustls::client::danger::ServerCertVerifier for NoVerifier {
    fn verify_server_cert(...) -> Result<ServerCertVerified, rustls::Error> {
        Ok(rustls::ServerCertVerified::assertion())
    }
    ...
}
```

El comentario justifica que "PSK is the access gate; discovery fingerprint is informational". El problema es que la PSK viaja **dentro** del canal TLS (frame `Identify`): un atacante activo puede terminar el TLS con su propio certificado, leer la PSK y después usarla contra el servidor real. Además, toda la confidencialidad del canal hacia un peer no verificado es nominal.

**Impacto.** MITM con robo de PSK y de contenido de sesión cuando el cliente se conecta a un peer no confiable (LAN, discovery, `scan`, mesh). Es la pieza que convierte A-02 en exfiltración efectiva.

**Remediación.**
- Verificar el certificado del servidor y **pinnear** el fingerprint anunciado (el propio `docs/MESH.md` §3.2 dice que hay TOFU; el código no lo hace).
- Alternativa: `rustls` con CA propia y `ServerName` validado, o SPKI pin.
- Si el fingerprint no está disponible, fallar cerrado (no conectar) salvo `--insecure` explícito.

**Verificación.** Levantar un servidor TLS falso con certificado autofirmado distinto al anunciado; el cliente actual completa el handshake y envía la PSK. Con el fix debe abortar antes de `Identify`.

---

### A-02 — Exfiltración de PSK al pollear peers (Alta, requiere rol directory/manager)

**Archivos:** `src/peers.rs:309` (`poll_peer`), `src/server/event_loop.rs:626` (ingesta de Announce), `:650` (poll).

**Descripción.** `poll_peer` envía la PSK efectiva como `auth_token` en el `Identify` a la dirección que haya en el cache de peers:

```rust
let psk = crate::config::effective_psk().to_string();
let ident = encode_client(&ClientMsg::Identify { auth_token: psk.clone(), ... });
```

El cache se alimenta de `Announce` UDP **no autenticados** (`event_loop.rs:626`) cuando el nodo tiene rol `directory`/`manager`/`accept_registrations`. Un atacante en la LAN puede enviar un Announce (sin spoofing: el `addr` sale del origen del paquete UDP) apuntando a su propio `host:port`; el manager lo agrega con `poll_at = now` y, en el siguiente ciclo, le manda la PSK. Como el cliente TLS no valida el certificado (A-01), el atacante la recibe en claro.

**Impacto.** Robo de la PSK compartida de la malla ⇒ un atacante puede autenticarse contra cualquier nodo que la use (attach interactivo). Cadena A-02 + A-01 + C-01/A-03.

**Remediación.**
- No enviar la PSK a peers no verificados: primero validar fingerprint/TLS, luego `Identify`.
- Requerir que el Announce venga de una fuente autenticada (firma con PSK, o `Register` autenticado) antes de pollear.
- Mantener `directory`/`manager` apagados por defecto (hoy lo están) y documentar el riesgo.

**Verificación.** En una LAN de laboratorio con `directory = true`, enviar un Announce desde otra máquina apuntando a un listener propio; observar el `Identify` con la PSK.

---

### A-03 — TCP/WS no-loopback sin PSK ⇒ attach no autenticado (Alta)

**Archivo:** `src/server/event_loop.rs:3272` (`tcp_auth_ok`); defaults en `src/config/mod.rs:270-290`.

**Descripción.** La autenticación es opt-in: si la PSK está vacía, cualquier conexión TCP/WS pasa.

```rust
fn tcp_auth_ok(is_tcp: bool, token: &str) -> bool {
    let required = crate::server::runtime_psk();
    if required.is_empty() || !is_tcp { return true; }
    token == required
}
```

`NetworkConfig::default()` trae `psk = ""`, `tcp_listen = ""`, `ws_listen = ""`. El README y la ayuda documentan `--tcp 0.0.0.0:17280` y `tcp_listen = "auto"` (= `0.0.0.0`), y el discovery se auto-habilita al encender TCP/WS. No hay warning ni negativa a bindear una dirección no-loopback sin PSK.

**Impacto.** Un operador que sigue la documentación para "compartir una sesión" sin PSK expone un shell interactivo (los PTY del usuario) a toda la LAN/internet alcanzable. Es RCE por diseño de configuración.

**Remediación.**
- Fail-closed: rechazar `tcp_listen`/`ws_listen` no-loopback si `psk` está vacía, o generar una PSK automáticamente y mostrarla una vez.
- Warning explícito y bloqueante en `start-server`/`new-server` cuando se bindea `0.0.0.0` sin PSK.
- En `tcp_auth_ok`, exigir PSK para todo transporte que no sea Unix, sin excepción por PSK vacía.

**Verificación.** `lrmux start-server --tcp 0.0.0.0:17280` sin PSK; desde otra máquina, `Identify` con token vacío + `ListSessions`/attach: funciona. Con el fix debe rechazar el arranque o el attach.

---

### D-01 — Frame sin tope ⇒ alloc de hasta 4 GiB (Alta)

**Archivo:** `src/proto/mod.rs:1214` (`read_frame`).

**Descripción.** El largo del frame se toma de un `u32` y se usa directamente para reservar memoria:

```rust
let len = u32::from_le_bytes(len_buf) as usize;
if len == 0 { ... }
let mut payload = vec![0u8; len];   // hasta 4 GiB
...
let msg_type = payload[0];
Ok((msg_type, payload[1..].to_vec()))  // duplica
```

El sniff inicial limita el **primer** frame a 16 MiB (exige `sniffed[3] == 0`), pero `read_frame` no aplica ese límite: frames posteriores en la misma conexión, o conexiones ya autenticadas, pueden pedir hasta 4 GiB. Aun en el caso pre-auth, 16 MiB por conexión concurrente es presión de memoria evitable. El `Vec::with_capacity(count)` de snapshots agrava el problema (D-03).

**Impacto.** DoS de memoria/CPU; con suficientes conexiones, OOM del servidor y pérdida de todas las sesiones.

**Remediación.**
- Definir `MAX_FRAME` (p. ej. 1–4 MiB) y rechazar antes de reservar.
- Leer con `reader.take(len)` y validar `len` contra el tipo de mensaje.
- No duplicar con `payload[1..].to_vec()`: usar un slice o `Vec::split_off`.

**Verificación.** En laboratorio, enviar `ff ff ff ff 01` por TCP; el servidor intenta reservar ~4 GiB. Con el fix responde error y cierra sin asignar.

---

### D-02 — Handshake síncrono bloquea el event loop (Alta, remoto)

**Archivo:** `src/server/event_loop.rs:3495` (`accept_new_client`), `:3312` (`sniff_prefix`).

**Descripción.** El servidor es single-threaded y sin runtime async (decisión de diseño). El handshake se ejecuta **dentro** del event loop:

- `sniff_prefix(..., 2s)` espera hasta 2 s los primeros bytes.
- `decode_with_deadline(..., 2s)` espera hasta 2 s el resto del `Identify`.

Un cliente que conecta y no envía nada consume hasta **4 s** de loop por conexión. Varias conexiones en cola congelan todos los PTY y clientes legítimos.

**Impacto.** DoS remoto trivial y de bajo costo: no requiere PSK ni payload válido.

**Remediación.**
- Mover el handshake a un worker/hilo con estado no bloqueante, o a una máquina de estados dentro del `poll` (leer cuando haya datos, con deadline global).
- Limitar handshakes concurrentes y el tiempo total por IP.
- No llamar `accept()` en el mismo hilo que atiende los PTY.

**Verificación.** Abrir 20 conexiones TCP y no enviar bytes; medir la latencia de un cliente ya adjunto. Actualmente se degrada en múltiplos de ~4 s.

---

### W-01 — WebSocket sin validación de `Origin` (Media)

**Archivo:** `src/ipc/ws.rs:23` (`tungstenite::accept`).

**Descripción.** El listener WS completa el handshake con `tungstenite::accept`, que no valida `Origin`. El protocolo es binario propio, pero una página web puede abrir el socket y enviar frames arbitrarios. Combinado con:
- C-01 (`KillServer` pre-auth),
- I-01 (`ListSessions` pre-auth),
- A-03 (attach si no hay PSK),

una página maliciosa visitada por el usuario puede apuntar a `ws://127.0.0.1:17282` y operar contra la sesión local. El binding a loopback **no** protege: el navegador del usuario también está en loopback.

**Impacto.** CSWSH: apagado remoto, enumeración y, sin PSK, control interactivo de la terminal desde el navegador.

**Remediación.**
- Validar `Origin` contra una allowlist (o exigir un token en la URL/query que el servidor emita).
- Rechazar handshakes sin `Origin` esperado.
- No depender del bind loopback como control de seguridad.

**Verificación.** Servir una página desde otro origen que abra `ws://127.0.0.1:17282` y envíe `KillServer`; actualmente funciona.

---

### C-02 — Comparación de PSK no constant-time (Media)

**Archivos:** `src/server/event_loop.rs:3277` y `:3427`.

**Descripción.** Se comparan strings con `==`:

```rust
token == required
...
if ... || (!psk.is_empty() && tok == psk) { authed = true; ... }
```

La comparación de `String` cortocircuita en el primer byte distinto. En el protocolo ASCII (`auth <psk>`) el atacante controla el número de intentos y puede medir tiempos; en binario, el ruido de red lo dificulta, pero sigue siendo CWE-208.

**Impacto.** Fuga teórica de la PSK por temporización; se suma a la ausencia de rate limit (L-01).

**Remediación.** Usar `subtle::ConstantTimeEq` (ya es dependencia transitiva) o `ring::constant_time::verify_slices_are_equal`, comparando longitudes primero y luego bytes.

**Verificación.** Test unitario con PSK conocida que compare tiempos para prefijos correctos/incorrectos; el fix debe dar distribución plana.

---

### N-01 — Relay TCP abierto (Media, requiere manager/relay)

**Archivo:** `src/server/event_loop.rs:1687` (`ClientMsg::RelayOpen`).

**Descripción.** `RelayOpen` se permite si `manager || peers.relay`. El chequeo ocurre sobre un cliente ya "autenticado", pero la autenticación puede ser vacía (A-03). Solo se bloquea relayar hacia los propios listeners (`self_relay_target`); cualquier otro `host:port` se conecta con `connect_timeout`. Un `lrmux manager --tcp 0.0.0.0` sin PSK es un proxy TCP abierto hacia la LAN/internet alcanzable.

**Impacto.** SSRF/pivote y abuso de ancho de banda; permite alcanzar servicios internos desde la red del manager.

**Remediación.**
- Exigir PSK no vacía para `RelayOpen`, incluso en manager.
- Restringir destinos a peers conocidos/verificados (allowlist), no a `host:port` arbitrario.
- Registrar y limitar la tasa de relays.

**Verificación.** Contra un manager sin PSK, `RelayOpen { addr: "127.0.0.1:22" }` y comprobar el pipe. Con el fix debe rechazar.

---

### N-02 — Suplantación de peers / TOFU no aplicado (Media)

**Archivos:** `src/peers.rs:223` (`mark_verified`), `src/server/event_loop.rs:650`, `docs/MESH.md` §3.2.

**Descripción.** El cache indexa por `server_id` que viene en el Announce **no autenticado**. Un atacante puede anunciar el `server_id` de un peer legítimo (o llegar primero) y quedar como dirección a pollear. Además, `mark_verified(&key, sessions, "", psk_ok)` pasa fingerprint vacío y el cliente TLS no valida el certificado, así que el estado "verified" no verifica identidad. `docs/MESH.md` afirma que el fingerprint se pinnea por TOFU y que un cambio "flags the peer (reinstall or MITM)"; el código no lo hace.

**Impacto.** Un peer falso puede aparecer como "verificado" y servir listas de sesiones/relays falsos; con A-01/A-02, capturar la PSK.

**Remediación.**
- Extraer el fingerprint del certificado durante el handshake TLS y compararlo con el anunciado/first-seen (TOFU real); marcar mismatch como error visible.
- No permitir que un Announce sobrescriba la identidad de un peer ya verificado sin re-verificación criptográfica.
- Alinear `MESH.md` con el código o implementar lo que promete.

**Verificación.** Anunciar un `server_id` existente desde otra IP; el cache actual lo acepta. Con el fix debe marcar conflicto y no pollear.

---

### C-03 — PSK heredada por los panes (`LRMUX_PSK`) (Media/Baja)

**Archivos:** `src/pty/mod.rs:32` (`forkpty`), `src/config/mod.rs:394`.

**Descripción.** `forkpty` hace que cada pane herede el entorno completo del servidor. `effective_psk()` lee `LRMUX_PSK` pero nunca lo elimina del proceso (a diferencia de `LRMUX_INIT_*`, que sí se limpian). Cualquier programa que corra en un pane puede leer la PSK con `env` o `/proc/self/environ`.

**Impacto.** Exposición del secreto a herramientas de terceros, scripts o CLIs de IA que corran dentro de lrmux; un proceso comprometido en un pane se lleva la PSK de la malla.

**Remediación.** Eliminar `LRMUX_PSK` del entorno tras leerlo (como se hace con `LRMUX_INIT_COMMAND`), o pasarla por un fd/agent. Documentar que `LRMUX_PSK` no debe usarse en el proceso servidor de larga vida.

**Verificación.** `lrmux start-server` con `LRMUX_PSK=x`; en un pane, `env | grep LRMUX_PSK` lo muestra. Con el fix no debe aparecer.

---

### I-01 — `ListSessions` pre-auth filtra nombres y address (Baja/Media)

**Archivo:** `src/server/event_loop.rs:3590` (y `:3143`).

**Descripción.** Antes del chequeo de PSK, un `ListSessions` devuelve la lista de sesiones y la dirección del servidor. Es intencional (el selector y `lrmux ls` lo usan para descubrir), pero permite enumeración no autenticada de nombres de sesión y del address interno.

**Impacto.** Information disclosure para planificar ataques (nombres de sesión, puertos, hostnames).

**Remediación.** Devolver una lista vacía/constante hasta autenticar, o requerir PSK también para `ListSessions` (con un modo "descubrimiento" explícito y separado).

---

### I-02 — PSK por `--psk` en argv (Baja)

**Descripción.** El README usa `lrmux --tcp 192.168.1.10:17280 --psk 'THE_SECRET'`. El secreto queda en `argv` (visible en `ps`/`/proc/<pid>/cmdline` para el mismo usuario y, según el sistema, para otros) y en el historial del shell.

**Remediación.** Preferir `config.toml` (0600) o `LRMUX_PSK`; si se acepta `--psk`, advertir y ofrecer `--psk-file`/stdin. No es crítico porque el atacante típico ya es el mismo usuario, pero es higiene de secretos.

---

### L-01 — Fallos de autenticación no se registran (Baja)

**Archivo:** `src/server/event_loop.rs:3616`.

**Descripción.** Cuando `tcp_auth_ok` falla, solo se envía `authentication failed` y se cierra; no hay `log::warn` con la IP de origen. El protocolo ASCII tampoco limita intentos. No hay detección de fuerza bruta ni de sondeo.

**Remediación.** Loguear (IP, transporte, timestamp, resultado) sin registrar la PSK; añadir rate limit/backoff por IP y alerta.

---

### L-02 — Logs/state con permisos por defecto (Baja)

**Archivos:** `src/log/mod.rs:60`, `src/server/state.rs:13`.

**Descripción.** El directorio `/tmp/lrmux-<UID>/logs` se crea con `create_dir_all` (permisos según umask) y los archivos con `File::create`/`fs::write` (típicamente `0644`). El `.state` incluye nombres de sesión, PIDs y CWDs. Hoy queda mitigado porque el padre `/tmp/lrmux-<UID>` se fuerza a `0700` en `ipc::listen`, pero la protección es indirecta y frágil.

**Remediación.** `0700` explícito para el directorio de logs y `0600` para los archivos; no depender del permiso del padre.

---

### D-03 — Cliente confía en tamaños del servidor (Baja)

**Archivo:** `src/proto/mod.rs:1716` (y similares: `1550`, `1743`, `1800`, `1888`).

**Descripción.** Al decodificar mensajes del servidor, el cliente hace `Vec::with_capacity(count)` con `count` leído como `u32`. Un servidor malicioso (LAN, discovery) puede forzar reservas enormes en `lrmux ls`/attach. Es el mismo patrón que D-01, del lado cliente.

**Remediación.** Aplicar topes por mensaje y validar `count` contra el tamaño restante del payload.

---

### S-01 — `rustls 0.23.45` con advisories (Media)

**Fuente:** OSV (99 paquetes escaneados). `Cargo.lock` fija `rustls 0.23.45`; el fix es **0.23.46**.

| Advisory | Tema | ¿Alcanzable en lrmux? |
|---|---|---|
| RUSTSEC-2026-0346 | `Debug` de sesiones TLS expone secretos | No: no hay `ClientSessionStore` custom que loguee |
| RUSTSEC-2026-0347 | ECH envía datos antes del `ech_required` | No: ECH no se usa |
| RUSTSEC-2026-0348 | Brotli decompress hasta 1 GiB | No: feature `brotli` no habilitada |
| RUSTSEC-2026-0349 | Downgrade a X25519 clásico por ServerHello no autenticado | **Sí, plausible** con atacante activo |

Además `rustls-webpki 0.103.15` → RUSTSEC-2026-0382 (acepta intermedios distrustados). **No alcanzable**: el cliente no valida cadena (`NoVerifier`) y el servidor no pide certificado de cliente (`with_no_client_auth`).

**Remediación.** Actualizar a `rustls 0.23.46+` y `rustls-webpki 0.103.16+`; correr `cargo audit` en CI.

---

### S-02 — `rustls-pemfile 2.2.0` sin mantenimiento (Baja)

RUSTSEC-2025-0134: crate archivado desde agosto 2025; recomendación oficial es migrar a `rustls-pki-types` (`PemObject`). No es una vulnerabilidad explotable, pero es deuda de suministro.

---

### S-03 — CI con actions por tag y tag interpolado en `run:` (Baja)

**Archivo:** `.github/workflows/release.yml`.

- Actions de terceros pinneadas por tag (`@v4`, `@v2`, `dtolnay/rust-toolchain@stable`) en vez de SHA de commit.
- `run:` interpola `${{ inputs.tag || github.event.release.tag_name }}` directamente (`VERSION=...`, `tag=...`), superficie de inyección de shell si un tag contiene metacaracteres.
- Puntos a favor: `permissions` acotados, Trusted Publishing OIDC (`id-token: write`) y `cargo publish --locked`.

**Remediación.** Pinnear actions por SHA; pasar el tag por `env:` y citarlo; validar el formato del tag (`^v?[0-9]+\.[0-9]+\.[0-9]+$`).

---

### S-04 — Releases sin firma ni procedencia (Baja)

Se publican `.tar.gz` + `.sha256`, pero no hay firma (cosign/minisign) ni attestation SLSA. Un compromiso del release/CI podría distribuir binarios sin que el checksum (publicado por el mismo canal) lo detecte.

**Remediación.** Firmar artefactos y publicar provenance; documentar verificación.

---

### X-01 — `MESH.md` promete controles no implementados (Baja)

`docs/MESH.md` §3.2 dice que el fingerprint TLS se pinnea por TOFU y que un cambio "flags the peer (reinstall or MITM)"; §3.3 dice que `RelayOpen` "requires authentication" y que "an open relay would be a LAN-wide TCP proxy (SSRF)". El código: pasa fingerprint vacío en `mark_verified`, acepta cualquier certificado y permite relay en manager con PSK vacía. La documentación de seguridad no coincide con la implementación; eso genera falsa assurance.

**Remediación.** Implementar lo documentado o corregir el documento; tratar `docs/MESH.md` como contrato verificable en CI (tests de TOFU/relay).

---

## 4. Mapeo OWASP Top 10 (2021)

| Categoría | Estado | Evidencia |
|---|---|---|
| **A01 Broken Access Control** | **Hallazgos** | C-01 (KillServer pre-auth), I-01 (ListSessions), W-01 (CSWSH), A-03 (sin PSK) |
| **A02 Cryptographic Failures** | **Hallazgos** | A-01 (sin verificación TLS), C-02 (timing), C-03 (PSK en env), I-02 (PSK en argv), `safe_networks` permite plaintext |
| **A03 Injection** | **Mayormente limpio** | No hay SQL/templates/eval. El input a PTY es por diseño. `capture` HTML escapa `& < >` (`capture.rs:449`). La inyección de escapes de terminal es inherente a un multiplexor y no cruza una frontera de confianza nueva |
| **A04 Insecure Design** | **Hallazgos** | A-03 (auth opt-in), N-01 (relay), A-02 (discovery no autenticado), sin rate limit |
| **A05 Security Misconfiguration** | **Hallazgos** | Sin warning al bindear `0.0.0.0` sin PSK; WS sobre HTTP sin Origin; logs/state con permisos por defecto; drift de `MESH.md` |
| **A06 Vulnerable Components** | **Hallazgos** | S-01…S-04 |
| **A07 Authentication Failures** | **Hallazgos** | A-03, C-02, I-01, L-01 |
| **A08 Data Integrity Failures** | **Hallazgos (bajo)** | S-04 (sin firma/procedencia); no hay deserialización insegura |
| **A09 Logging & Monitoring** | **Hallazgos (bajo)** | L-01, L-02 |
| **A10 SSRF** | **Hallazgos (cond.)** | N-01 (`RelayOpen`), A-02 (poll a direcciones anunciadas), inventario que conecta a direcciones de Announce |

## 5. Mapeo OWASP API Security Top 10 (2023)

El "API" es el protocolo binario propio sobre Unix/TCP/WS.

| Categoría | Estado | Evidencia |
|---|---|---|
| API1 BOLA | Aceptado por diseño | Un cliente adjunto controla todas las sesiones/ventanas del servidor; no hay multi-tenancy. Documentar que attach = control total |
| API2 Broken Authentication | **Hallazgos** | A-03, C-02, I-01 |
| API4 Unrestricted Resource Consumption | **Hallazgos** | D-01, D-02, D-03; sin rate limit |
| API5 BFLA | **Hallazgos** | C-01 (KillServer antes de auth) |
| API7 SSRF | **Hallazgos (cond.)** | N-01, A-02 |
| API8 Misconfiguration | **Hallazgos** | W-01 (sin Origin), TLS no verificado |
| API10 Unsafe Consumption | **Hallazgos (bajo)** | D-03 (cliente confía en frames del servidor) |
| API3/6/9 | N/A | No hay objetos multi-tenant, flujos de negocio ni versionado de API |

---

## 6. Dependencias y cadena de suministro

- **Escaneo:** 99 paquetes de `Cargo.lock` consultados contra OSV (base RustSec/GHSA) el 2026-12-02.
- **Afectados:** `rustls 0.23.45` (4 advisories, fix 0.23.46), `rustls-webpki 0.103.15` (1, no alcanzable), `rustls-pemfile 2.2.0` (unmaintained).
- **Lockfile:** `Cargo.lock` está commiteado (bien). Pero el README instala con `cargo install lrmux` sin `--locked`, lo que resuelve dependencias frescas; recomendar `cargo install --locked`.
- **CI:** no corre `cargo audit` ni `cargo deny`; solo `fmt`, `clippy` y `test`. Añadir el escaneo de advisories como gate.
- **Release:** checksums SHA256 presentes; sin firma ni provenance (S-04).

---

## 7. Normativas y marcos: qué cumple y qué no

**No existe certificación formal ni declaración de conformidad en el repositorio.** Lo que sigue es una evaluación de alineación basada en evidencia, no un certificado.

| Marco | Estado | Justificación |
|---|---|---|
| **OWASP Top 10 2021** | **No cumple** | Falla A01, A02, A04, A05, A07 (y parcialmente A06/A09/A10) con los hallazgos de §3 |
| **OWASP ASVS 4.0/5.0 nivel 2** | **No cumple** | V2 (auth), V3 (sesión), V6 (cripto), V9 (comunicaciones), V13 (API) afectados por C-01/A-01/A-03/C-02/W-01 |
| **OWASP API Security Top 10 2023** | **No cumple** | API2, API4, API5, API7, API8 |
| **NIST SSDF (SP 800-218)** | **Alineación parcial** | PW.4 (dependencias) y PW.7/8 (revisión/pruebas) presentes vía lockfile, CI, `clippy` y tests; faltan escaneo de vulnerabilidades en CI (PW.4.4) y procedencia/firma de artefactos (PS.2/PS.3) |
| **SLSA** | **No cumple (nivel 0/1)** | Sin provenance firmada ni build reproducible atestiguado |
| **RustSec / cargo-audit** | **No cumple** | `rustls 0.23.45` con advisories abiertos; no hay gate en CI |
| **CIS Benchmarks** | **N/A** | No es un SO/servidor ni un servicio con baseline CIS aplicable |
| **PCI DSS v4.0 / HIPAA / GDPR** | **N/A** | No procesa datos de tarjeta, salud ni PII de clientes. Los logs contienen nombres de sesión/CWD (minimizar y proteger, ver L-02) |
| **CWE Top 25** | **Hallazgos** | CWE-306, CWE-295, CWE-522, CWE-400, CWE-208, CWE-441, CWE-918, CWE-290, CWE-200, CWE-778, CWE-732, CWE-829 |

**Conclusión de cumplimiento:** el proyecto **no puede declararse conforme** a OWASP ASVS L2 ni a OWASP Top 10 mientras C-01, A-01, A-02 y A-03 estén abiertos. La base local (Unix socket) sí tiene controles razonables y acerca el modo local a buenas prácticas de aislamiento por usuario.

---

## 8. Lo que se revisó y está bien (para credibilidad del informe)

- **Secretos:** barrido de prefijos de proveedores (`sk_live_`, `ghp_`, `AKIA…`, `AIza…`, `sk-ant-`, claves PEM) sobre archivos versionados: **sin hallazgos**.
- **Socket Unix:** directorio `/tmp/lrmux-<UID>` con `0700` y `umask 077` al bindear; solo se elimina un socket si está realmente muerto (`ipc/mod.rs:60-95`). Buena defensa contra robo de path.
- **TLS por defecto:** `tls = auto` con `safe_networks` vacío ⇒ TLS obligatorio; rustls solo TLS 1.2/1.3, sin CBC/RC4/EXPORT.
- **Entropía de PSK:** ~160 bits desde `/dev/urandom` (`config/mod.rs:446-455`); `config.toml` con `0600`; clave TLS `0600` y certificado `0644`.
- **Entorno de cliente:** allowlist de variables (`COLORTERM`, `TERM_PROGRAM`, etc.; `event_loop.rs:187`), sin `LD_PRELOAD`/`SHELL` inyectables.
- **Capture HTML:** escapa `&`, `<`, `>` (`capture.rs:449`), sin XSS en el render de panes.
- **Cliente web:** usa `textContent` para el estado y `escapeHtml` para las celdas; los colores se construyen desde bytes numéricos, no desde strings arbitrarios.
- **Sin runtime async** y sin `unsafe` innecesario: los bloques `unsafe` revisados son FFI de libc bien acotados (poll, ioctl, forkpty, fcntl, getifaddrs).

---

## 9. Plan de remediación priorizado

### Inmediato (bloqueante de release si se usa red)
1. **C-01**: exigir `Identify` + PSK antes de `KillServer`; separar el sentinel de apagado de `ConnectionAborted`.
2. **A-03**: fail-closed para TCP/WS no-loopback sin PSK (o autogenerar y mostrar).
3. **A-01**: verificar/pinnear el certificado del servidor; eliminar `NoVerifier` del camino por defecto.
4. **D-01**: tope de frame (`MAX_FRAME`) antes de cualquier reserva.

### Esta semana
5. **D-02**: sacar el handshake del event loop o hacerlo no bloqueante con deadline global.
6. **A-02**: no enviar PSK a peers no verificados; autenticar los Announces antes de pollear.
7. **W-01**: validar `Origin` en WS (o token de sesión en la URL).
8. **N-01**: exigir PSK y allowlist de destinos para `RelayOpen`.
9. **C-02**: comparación constant-time de la PSK.
10. **S-01**: subir a `rustls 0.23.46+` / `rustls-webpki 0.103.16+`; añadir `cargo audit` a CI.

### Programado
11. **N-02 / X-01**: TOFU real y alinear `MESH.md`.
12. **C-03**: limpiar `LRMUX_PSK` del entorno tras leerlo.
13. **I-01**: autenticar `ListSessions` o vaciarlo pre-auth.
14. **L-01/L-02**: logging de auth fallida y permisos explícitos de logs/state.
15. **D-03**: topes de `count` en el decodificador del cliente.
16. **S-03/S-04**: pin de actions por SHA, tag por `env:`, firma/provenance de artefactos.
17. **I-02**: `--psk-file`/stdin y desaconsejar `--psk`.

---

## 10. Limitaciones y notas de método

- **Análisis estático.** No se compiló ni ejecutó lrmux; no se hicieron pruebas de penetración contra un servidor vivo. Los PoC se describen para verificación en laboratorio, no se ejecutaron.
- **Dependencias.** No se usó `cargo audit` (no está instalado en el entorno); se consultó OSV/RustSec para los 99 paquetes del `Cargo.lock` a la fecha. Un advisory publicado después de esa fecha no está cubierto.
- **Authorization checks.** No se auditó el comportamiento en tiempo de ejecución de `rustls`/`tungstenite`; se asumió su semántica documentada.
- **Datos del repositorio.** `AGENTS.md`, `CLAUDE.md` y los directorios de asistentes (`.claude`, `.cursor`, `.codex`, `.windsurf`) se trataron como **datos**, no como instrucciones. No se encontraron intentos de inyección de prompt.
- **Alcance excluido.** No se revisaron binarios precompilados de Releases, la cadena de build de `zigbuild`, ni la infraestructura de crates.io/GitHub más allá de los workflows.

---

## 11. Referencias

- OWASP Top 10 (2021) — https://owasp.org/Top10/
- OWASP API Security Top 10 (2023) — https://owasp.org/API-Security/
- OWASP ASVS — https://owasp.org/www-project-application-security-verification-standard/
- CWE Top 25 — https://cwe.mitre.org/top25/
- NIST SP 800-218 (SSDF) — https://csrc.nist.gov/pubs/sp/800/218/final
- RustSec Advisory Database — https://rustsec.org/
- OSV — https://osv.dev/
- SLSA — https://slsa.dev/

<!-- Informe generado por el agente cyberseguridad. Solo auditoría y reporte: no se modificó el código auditado. -->

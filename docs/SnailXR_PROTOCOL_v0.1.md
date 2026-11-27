# SnailXR
## PROTOCOL.md
### Protocolo de comunicación v0.1

> **Estado:** Borrador técnico inicial  
> **Proyecto:** SnailXR  
> **Objetivo:** Definir cómo se comunican el servidor PC y el cliente XR sin acoplar el protocolo a SteamVR, OpenXR, un codec específico o un transporte específico.

---

# 1. Objetivos del protocolo

El protocolo de SnailXR debe permitir transmitir de forma eficiente y medible:

- control de sesión;
- negociación de capacidades;
- sincronización temporal;
- tracking de HMD;
- tracking de controladores;
- video;
- telemetría;
- audio;
- haptics;
- eventos de recuperación;
- estadísticas de red.

El protocolo debe priorizar:

```text
baja latencia
poca sobrecarga
tolerancia a pérdida
compatibilidad futura
versionado
facilidad de depuración
independencia del transporte
```

---

# 2. Principios principales

## 2.1 Protocol != Transport

El protocolo define qué significa un mensaje. El transporte define cómo llega ese mensaje.

Ejemplo:

```text
TrackingPacket
```

puede viajar mediante:

```text
UDP
QUIC Datagram
otro transporte futuro
```

sin cambiar su significado.

## 2.2 Datos realtime no deben acumularse

Para tracking y video:

```text
old data != valuable data
```

Un paquete antiguo puede ser peor que un paquete descartado.

Por eso el protocolo debe permitir:

```text
sequence numbers
timestamps
frame ids
drop detection
reordering detection
```

## 2.3 Todo debe ser versionable

```rust
pub const PROTOCOL_MAGIC: u32 = 0x534E5852; // "SNXR"
pub const PROTOCOL_MAJOR: u16 = 0;
pub const PROTOCOL_MINOR: u16 = 1;
```

```text
major
→ incompatibilidad estructural

minor
→ nuevas capacidades compatibles
```

---

# 3. Identidad de sesión

Cada conexión entre PC y visor tendrá un `SessionId`.

```rust
pub struct SessionId(pub u128);
```

El `SessionId` debe aparecer en los mensajes relevantes para evitar mezclar paquetes de sesiones distintas.

---

# 4. Tipos de mensaje

```rust
pub enum MessageType {
    ClientHello,
    ServerHello,
    CapabilityUpdate,
    ClockSyncRequest,
    ClockSyncResponse,
    Tracking,
    Video,
    Audio,
    Haptics,
    Telemetry,
    StreamStart,
    StreamReady,
    StreamStop,
    KeyframeRequest,
    Heartbeat,
    Disconnect,
}
```

---

# 5. Canales lógicos

```text
CONTROL
TRACKING
VIDEO
AUDIO
HAPTICS
TELEMETRY
```

Aunque varios canales compartan el mismo socket o transporte físico, sus semánticas deben permanecer independientes.

## CONTROL

```text
reliable
ordered
low frequency
```

Ejemplos:

```text
ClientHello
ServerHello
StartStream
StopStream
CodecConfig
Recenter
RuntimeInfo
Disconnect
KeyframeRequest
```

## TRACKING

```text
unreliable
low latency
latest-state-wins
```

Contiene:

```text
HMD pose
controller poses
velocities
input state
tracking flags
predicted display time
```

## VIDEO

```text
unreliable
ordered per frame
latency-sensitive
```

Cada frame tendrá:

```text
FrameId
packet count
packet index
presentation target
codec metadata
```

## AUDIO

```text
realtime
sequenced
small buffer allowed
```

## HAPTICS

```text
realtime
small messages
```

## TELEMETRY

```text
low priority
droppable
```

Nunca debe retrasar tracking o video.

---

# 6. Header común

Ejemplo conceptual:

```rust
pub struct CommonHeader {
    pub magic: u32,
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub message_type: u8,
    pub flags: u8,
    pub payload_len: u16,
    pub session_short_id: u32,
}
```

El tamaño exacto deberá validarse mediante benchmarks.

---

# 7. Endianness y serialización

SnailXR usará:

```text
little-endian
```

para enteros multi-byte.

Evitar en rutas realtime:

```text
JSON
XML
```

Opciones binarias a evaluar:

```text
manual binary layout
postcard
bincode
rkyv
custom serializer
```

La decisión final debe tomarse mediante benchmark.

---

# 8. Handshake

```text
Quest
  │
  │ ClientHello
  ▼
PC
  │
  │ ServerHello
  ▼
Quest
  │
  │ CapabilityAck
  ▼
PC
```

## ClientHello

```rust
pub struct ClientHello {
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub client_name: String,
    pub device_type: DeviceType,
    pub capabilities: ClientCapabilities,
}
```

Capacidades:

```text
supported refresh rates
supported codecs
max decode resolution
hardware decoder info
OpenXR features
tracking capabilities
controller capabilities
audio support
haptics support
```

## ServerHello

```rust
pub struct ServerHello {
    pub accepted_protocol_major: u16,
    pub accepted_protocol_minor: u16,
    pub session_id: SessionId,
    pub selected_runtime: RuntimeKind,
    pub capabilities: ServerCapabilities,
}
```

Incluye:

```text
GPU
encoder backends
available codecs
runtime backend
max stream resolution
supported transport modes
```

---

# 9. Independencia de SteamVR

SteamVR no es requisito del protocolo.

```rust
pub enum RuntimeKind {
    SteamVr,
    OpenXr,
    Monado,
    Mock,
    Custom,
    Unknown,
}
```

El protocolo, tracking, timing y video deben funcionar de forma genérica independientemente del runtime seleccionado.

---

# 10. Negotiation de capacidades

```text
ClientCapabilities
+
ServerCapabilities
↓
SelectedStreamConfig
```

```rust
pub struct SelectedStreamConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub bitrate_bps: u32,
    pub audio_enabled: bool,
}
```

---

# 11. Sincronización temporal

Intercambio de cuatro tiempos:

```text
Quest sends T1
        ↓
PC receives T2

PC sends T3
        ↓
Quest receives T4
```

```rust
pub struct ClockSyncRequest {
    pub sequence: u32,
    pub t1: u64,
}
```

```rust
pub struct ClockSyncResponse {
    pub sequence: u32,
    pub t1: u64,
    pub t2: u64,
    pub t3: u64,
}
```

El cliente obtiene `T4` localmente.

Objetivos:

```text
RTT
clock offset
clock drift
confidence
```

Los relojes deben ser monotónicos.

---

# 12. Tracking

```rust
pub struct TrackingPacket {
    pub sequence: u32,
    pub sample_time: u64,
    pub predicted_display_time: u64,
    pub head: TrackedPose,
    pub left: Option<ControllerState>,
    pub right: Option<ControllerState>,
}
```

## TrackedPose

```rust
pub struct TrackedPose {
    pub position: [f32; 3],
    pub orientation: [f32; 4],
    pub linear_velocity: [f32; 3],
    pub angular_velocity: [f32; 3],
    pub flags: PoseFlags,
}
```

Flags:

```text
POSITION_VALID
ORIENTATION_VALID
LINEAR_VELOCITY_VALID
ANGULAR_VELOCITY_VALID
TRACKED
PREDICTED
```

## ControllerState

```rust
pub struct ControllerState {
    pub pose: TrackedPose,
    pub buttons: u32,
    pub trigger: f32,
    pub grip: f32,
    pub thumbstick: [f32; 2],
}
```

---

# 13. Semántica de tracking

Cada paquete tendrá `tracking_sequence`.

Ejemplo:

```text
1000
1001
998
```

998 se descarta.

Política:

```text
latest-state-wins
```

Si existen:

```text
Pose 100
Pose 101
Pose 102
```

y solo puede procesarse una:

```text
usar 102
```

---

# 14. FrameId

Cada frame recibe:

```rust
pub struct FrameId(pub u64);
```

El mismo ID debe sobrevivir:

```text
capture
encode
packetize
network
decode
warp
scale
present
```

---

# 15. Metadata de frame

```rust
pub struct VideoFrameMetadata {
    pub frame_id: FrameId,
    pub source_timestamp: u64,
    pub target_display_time: u64,
    pub codec: VideoCodec,
    pub flags: FrameFlags,
}
```

Flags posibles:

```text
KEYFRAME
REFERENCE_FRAME
DISCARDABLE
CONFIG_CHANGED
END_OF_STREAM
```

---

# 16. Fragmentación de video

```text
EncodedFrame
 ↓
Packetizer
 ↓
VideoPacket 0
VideoPacket 1
VideoPacket 2
...
```

Cada paquete debe incluir:

```text
frame_id
packet_index
packet_count
```

Ejemplo:

```rust
pub struct VideoPacketHeader {
    pub frame_id: u64,
    pub sequence: u32,
    pub packet_index: u16,
    pub packet_count: u16,
    pub flags: u16,
    pub payload_len: u16,
}
```

---

# 17. MTU

No asumir automáticamente 1500 bytes.

Punto experimental inicial:

```text
~1200 bytes de payload
```

El valor final debe validarse según transporte, plataforma y red.

---

# 18. FrameAssembler

```text
VideoPacket
 ↓
FrameAssembler
 ↓
EncodedFrame
```

Debe detectar:

```text
packet missing
duplicate packet
late packet
wrong frame
corrupt packet
```

---

# 19. Deadline del frame

Un frame incompleto no debe esperar indefinidamente.

La decisión debe considerar:

```text
target_display_time
current_time
estimated decode time
```

Si ya no puede presentarse a tiempo:

```text
drop frame
```

---

# 20. Keyframe recovery

```text
Quest
 ↓
KeyframeRequest
 ↓
PC
```

```rust
pub struct KeyframeRequest {
    pub reason: KeyframeReason,
    pub last_good_frame: FrameId,
}
```

Razones:

```text
DECODER_DESYNC
FRAME_LOSS
CODEC_RESET
STREAM_RECOVERY
```

---

# 21. FEC

Forward Error Correction será opcional.

El protocolo debe reservar metadata para soportarla, pero:

```text
FEC != MVP requirement
```

Debe evaluarse por:

```text
packet loss recovered
added bandwidth
CPU/GPU cost
added latency
```

---

# 22. Retransmisión

No retransmitir video automáticamente.

Antes de retransmitir:

```text
remaining_time_to_display
>
estimated_retransmit_cost
```

Si no:

```text
drop
```

---

# 23. Métricas de red

Mantener por canal:

```text
received_packets
expected_packets
lost_packets
duplicate_packets
reordered_packets
```

También:

```text
RTT
jitter
bandwidth
```

---

# 24. Telemetría

```rust
pub struct TelemetrySnapshot {
    pub rtt_us: u32,
    pub jitter_us: u32,
    pub packet_loss_ppm: u32,
    pub encode_us: u32,
    pub decode_us: u32,
    pub frame_age_us: u32,
    pub queue_depth: u16,
}
```

Debe ser compacta y de baja prioridad.

---

# 25. Trace events

Eventos internos:

```text
TrackingSampled
TrackingSent
TrackingReceived

FrameCaptured
EncodeStart
EncodeEnd
Packetized

VideoReceived
DecodeStart
DecodeEnd
WarpStart
WarpEnd
Presented
```

No todos tienen que viajar por red.

---

# 26. Inicio de stream

```text
PC
 ↓
StreamStart
 ↓
Quest
 ↓
StreamReady
 ↓
PC
 ↓
Video begins
```

```rust
pub struct StreamStart {
    pub config: SelectedStreamConfig,
    pub stream_id: u32,
    pub initial_frame_id: u64,
}
```

---

# 27. Detención de stream

```rust
pub struct StreamStop {
    pub stream_id: u32,
    pub reason: StreamStopReason,
}
```

Razones:

```text
USER_REQUEST
RUNTIME_STOP
NETWORK_FAILURE
CODEC_FAILURE
RECONFIGURE
```

---

# 28. Configuración dinámica

Cambios de:

```text
bitrate
resolution
codec params
refresh rate
```

deben ser explícitos.

```rust
pub struct StreamConfigUpdate {
    pub config_revision: u32,
    pub effective_from_frame: FrameId,
    pub new_config: StreamConfigDelta,
}
```

Esto evita modificar configuración a mitad de un frame.

---

# 29. Revision numbers

Cada configuración tendrá:

```text
config_revision
```

Ejemplo:

```text
rev 1
rev 2
rev 3
```

Los frames pueden indicar qué revisión estaba activa.

---

# 30. Compatibilidad con SnailFlow

El futuro controlador adaptativo podrá producir:

```text
StreamConfigUpdate
```

sin cambiar la arquitectura básica.

---

# 31. Metadata para SnailScale

Posibles campos:

```text
source_resolution
display_resolution
scale_mode
```

No deben afectar el protocolo base cuando SnailScale esté desactivado.

---

# 32. Metadata para SnailWarp

Puede requerir:

```text
original_pose
predicted_pose
target_display_time
optional depth metadata
optional motion metadata
```

Estas funciones deben negociarse mediante capacidades.

---

# 33. Extensiones opcionales

```rust
pub struct Extensions {
    pub depth_stream: bool,
    pub motion_vectors: bool,
    pub foveation: bool,
    pub eye_tracking: bool,
    pub hand_tracking: bool,
}
```

Regla:

```text
unknown optional field
→ ignore

unknown mandatory feature
→ reject handshake
```

---

# 34. Compatibilidad entre versiones

Ejemplo:

```text
Client 0.1 + Server 0.1
→ compatible

Client 0.2 + Server 0.1
→ compatible si las capacidades requeridas existen

Client 1.0 + Server 0.x
→ reject
```

---

# 35. Errores de protocolo

```rust
pub struct ProtocolErrorMessage {
    pub code: ProtocolErrorCode,
    pub severity: ErrorSeverity,
    pub related_sequence: Option<u32>,
}
```

Severidades:

```text
INFO
RECOVERABLE
SESSION_FATAL
PROTOCOL_FATAL
```

---

# 36. Seguridad

Aunque el prototipo inicial funcione en LAN, la arquitectura debe prever:

```text
pairing
authentication
session keys
encryption
replay protection
```

Nunca usar secretos hardcodeados.

---

# 37. Pairing

Propuesta futura:

```text
Quest muestra código
PC introduce código
↓
se establece confianza
```

Después:

```text
persistent device identity
```

---

# 38. Cifrado y replay protection

La versión comercial debe proteger:

```text
control
tracking
session metadata
```

Mensajes críticos deben incluir:

```text
session id
sequence number
timestamp
```

El mecanismo criptográfico exacto dependerá del transporte final.

---

# 39. Discovery

El descubrimiento será separado del protocolo realtime.

Posibles métodos:

```text
LAN broadcast
multicast
mDNS
manual IP
```

Después del descubrimiento comienza el handshake.

---

# 40. Máquina de estados

```text
Disconnected
 ↓
Discovering
 ↓
Connecting
 ↓
Handshaking
 ↓
Ready
 ↓
Streaming
 ↓
Recovering
 ↓
Streaming
 ↓
Disconnecting
 ↓
Disconnected
```

Durante recuperación:

```text
tracking may continue
video may pause
decoder may reset
keyframe may be requested
clock sync may refresh
```

---

# 41. Heartbeat

```rust
pub struct Heartbeat {
    pub sequence: u32,
    pub local_time: u64,
}
```

Usos:

```text
connection health
timeout detection
clock health
```

---

# 42. Timeouts

Deben ser configurables:

```text
control timeout
session timeout
frame timeout
heartbeat timeout
```

No hardcodearlos en múltiples crates.

---

# 43. Audio

```rust
pub struct AudioPacket {
    pub sequence: u32,
    pub timestamp: u64,
    pub frame_count: u16,
    pub payload: Bytes,
}
```

Codec de audio pendiente de definición.

---

# 44. Haptics

```rust
pub struct HapticCommand {
    pub controller: ControllerId,
    pub amplitude: f32,
    pub frequency_hz: f32,
    pub duration_us: u32,
    pub start_time: u64,
}
```

---

# 45. Input

Inputs discretos pueden viajar con tracking:

```text
buttons
trigger
grip
thumbstick
touch state
```

La estructura debe ser extensible.

---

# 46. Prioridad conceptual

```text
1. tracking
2. control critical
3. video
4. audio
5. haptics
6. telemetry
```

La prioridad real debe validarse mediante benchmarks.

---

# 47. Backpressure

Cuando una capa no pueda seguir:

```text
do not grow queue indefinitely
```

Opciones:

```text
drop old frame
drop telemetry
replace tracking state
reduce bitrate
```

---

# 48. Invariantes del protocolo

```text
Every video frame has FrameId.

Every realtime packet has a sequence number.

Every realtime sample has monotonic timing information where applicable.

Every packet belongs to a session.

Old tracking packets are never processed as current state.

Telemetry never blocks realtime paths.

Unknown mandatory protocol versions are rejected.

Runtime-specific behavior never leaks into protocol core.
```

---

# 49. Debug mode

Debe poder registrar:

```text
packet type
sequence
frame id
send timestamp
receive timestamp
packet size
drop reason
```

Sin registrar payload de video por defecto.

---

# 50. Captura de protocolo

Se podrá estudiar un formato propio:

```text
.snailcap
```

Objetivo:

```text
replay
analysis
debugging
network simulation
```

---

# 51. Simulación de red

Tests deben incluir:

```text
latency
jitter
packet loss
reordering
duplication
bandwidth cap
bursty loss
```

---

# 52. Tests mínimos

```text
valid handshake
invalid version
capability mismatch
tracking reorder
video packet loss
duplicate packet
frame timeout
keyframe request
disconnect
reconnect
```

---

# 53. Fuzzing

El parser debe soportar pruebas con:

```text
malformed packet
random lengths
invalid enums
overflow attempts
truncated payload
```

Un paquete inválido nunca debe causar crash.

---

# 54. Límites de tamaño

Cada tipo debe tener límites explícitos:

```text
control message max size
tracking max size
telemetry max size
video payload max size
```

Nunca confiar en tamaños enviados por el peer sin validación.

---

# 55. Política de memoria

Las rutas realtime deben minimizar:

```text
heap allocation
reallocation
copying
temporary buffers
```

El protocolo debe facilitar reutilización de buffers.

---

# 56. Objetivo zero-copy

Objetivo futuro:

```text
network buffer
↓
frame assembler
↓
decoder
```

con el menor número posible de copias.

---

# 57. Roadmap del protocolo

## v0.1

```text
handshake
capabilities
clock sync
tracking
telemetry
basic video packetization
```

## v0.2

```text
audio
haptics
dynamic stream config
recovery improvements
```

## v0.3

```text
FEC experiments
pairing
security
advanced telemetry
```

## v0.4+

```text
depth metadata
motion metadata
foveation
SnailWarp extensions
SnailScale extensions
```

Implementation note (2026-09-06): this original roadmap predates the measured
M4/M6 work. The implemented v0.4 is intentionally smaller: it appends a
mandatory nonzero reference-space generation to tracking, separates position
and orientation tracking provenance, and assigns optional head/controller pose
and controller-input-snapshot capabilities. The authoritative byte layout is
`crates/snail-protocol/WIRE_FORMAT.md`; depth, motion-image metadata,
foveation, SnailWarp, and SnailScale remain deferred.

---

# 58. Scope del protocolo MVP

Primero:

```text
ClientHello
ServerHello
ClockSyncRequest
ClockSyncResponse
TrackingPacket
Heartbeat
TelemetrySnapshot
Disconnect
```

Después:

```text
StreamStart
StreamReady
VideoPacket
KeyframeRequest
StreamStop
```

---

# 59. Definition of Done de un mensaje

Un nuevo mensaje no está terminado hasta tener:

```text
documentación
version behavior
serialization test
invalid-input test
size limit
sequence semantics
timestamp semantics
recovery behavior
```

---

# 60. Reglas para Codex

Agregar a `AGENTS.md`:

```markdown
## Protocol rules

The SnailXR protocol is transport-independent.

Do not add SteamVR, OpenXR, Android, codec-backend,
Tokio runtime, UI, or platform-specific dependencies
to protocol crates.

Every realtime packet must include:
- session identity
- sequence information
- monotonic timing information where applicable

Every video frame must retain the same FrameId
through the complete pipeline.

Do not introduce unbounded packet queues.

Do not add retransmission behavior without considering
the target display deadline.

Protocol changes require:
- documentation update
- compatibility review
- tests
- benchmark if realtime packet size changes
```

---

# 61. Diagrama resumido

```text
                       SNAILXR PROTOCOL

Quest                                           PC
 │                                              │
 │──────────── ClientHello ────────────────────>│
 │<─────────── ServerHello ─────────────────────│
 │                                              │
 │──────────── ClockSync ──────────────────────>│
 │<─────────── ClockSync ───────────────────────│
 │                                              │
 │──────────── Tracking ───────────────────────>│
 │──────────── Tracking ───────────────────────>│
 │                                              │
 │<─────────── StreamStart ─────────────────────│
 │──────────── StreamReady ────────────────────>│
 │                                              │
 │<══════════ VIDEO PACKETS ════════════════════│
 │<══════════ VIDEO PACKETS ════════════════════│
 │                                              │
 │──────────── Telemetry ──────────────────────>│
 │<─────────── Haptics ─────────────────────────│
 │                                              │
 │──────────── KeyframeRequest ────────────────>│
 │<══════════ KEYFRAME ═════════════════════════│
 │                                              │
 │──────────── Disconnect ─────────────────────>│
```

---

# 62. Filosofía final

SnailXR debe favorecer:

```text
fresh data over old data
measurement over assumptions
bounded memory over unlimited queues
deadlines over perfect delivery
modularity over runtime coupling
compatibility over shortcuts
```

El protocolo debe estar diseñado pensando en una experiencia VR realtime, no como un protocolo genérico de transferencia de archivos.

# PROJECT STRAWBERRY
## Arquitectura técnica v0.1
### Nombre comercial pendiente de definir

> **Nota de identidad:** “Project Strawberry” es un nombre provisional de desarrollo.  
> El nombre comercial definitivo todavía no está decidido y **no debe quedar acoplado a la arquitectura interna**.
>
> Para evitar cambios masivos cuando se elija la marca final, los crates y módulos base usarán nombres técnicos neutrales siempre que sea posible.

---

# 1. Objetivo

Project Strawberry es una plataforma PCVR inalámbrica de baja latencia, escrita principalmente en Rust, diseñada para conectar una computadora con un visor autónomo de realidad virtual.

Sus prioridades son:

- baja latencia;
- estabilidad;
- mantenibilidad;
- modularidad;
- medición precisa;
- capacidad de sustituir componentes;
- compatibilidad con distintos runtimes XR;
- funcionamiento con o sin SteamVR;
- evolución futura hacia reproyección, SpaceWarp-like, reescalado inteligente y adaptación dinámica.

La arquitectura debe permitir evolucionar durante años sin convertir el proyecto en un sistema monolítico.

---

# 2. Principio arquitectónico principal

> El camino crítico realtime debe ser pequeño, predecible, medible y desacoplado de UI, configuración, telemetría pesada y servicios secundarios.

Elementos secundarios:

```text
GUI
logs
discovery
actualizaciones
configuración
telemetría agregada
diagnósticos
```

Nunca deben bloquear:

```text
tracking
network RX/TX
encode
decode
frame scheduling
presentation
```

---

# 3. SteamVR debe ser opcional

Project Strawberry **no dependerá estructuralmente de SteamVR**.

SteamVR será solamente uno de los posibles backends PCVR.

La arquitectura deberá soportar:

```text
Modo A
SteamVR / OpenVR backend

Modo B
OpenXR-compatible runtime backend

Modo C
Runtime alternativo como Monado

Modo D
Runtime propio o integración directa futura
```

Esto significa:

```text
PROJECT STRAWBERRY
        │
        ├── SteamVR
        │
        ├── OpenXR Runtime
        │
        ├── Monado
        │
        └── otros runtimes futuros
```

SteamVR nunca será parte del core.

---

# 4. Qué significa “funcionar sin SteamVR”

No utilizar SteamVR no significa eliminar la necesidad de un runtime XR en la PC.

Para ejecutar aplicaciones PCVR se necesita algún componente que actúe como runtime o capa de integración.

Por eso existirán distintos backends.

## SteamVR mode

```text
Game
 ↓
SteamVR
 ↓
Strawberry Runtime Adapter
 ↓
Streaming Pipeline
```

## OpenXR-native mode

```text
Game / OpenXR Application
 ↓
OpenXR Runtime Backend
 ↓
Strawberry Runtime Adapter
 ↓
Streaming Pipeline
```

## Monado mode

```text
Game / OpenXR Application
 ↓
Monado
 ↓
Strawberry Runtime Adapter
 ↓
Streaming Pipeline
```

## Future custom runtime

```text
Game / OpenXR Application
 ↓
Strawberry XR Runtime
 ↓
Streaming Pipeline
```

La implementación de un runtime OpenXR completo propio será considerada investigación futura y no requisito del MVP.

---

# 5. Arquitectura física

```text
┌──────────────────────────────┐
│              PC              │
│                              │
│      Strawberry Server       │
│                              │
│ Runtime Adapter              │
│ Encoder                      │
│ Networking                   │
│ Timing                       │
│ Telemetry                    │
└──────────────┬───────────────┘
               │
               │ Wi-Fi / LAN
               │
┌──────────────▼───────────────┐
│            QUEST             │
│                              │
│      Strawberry Client       │
│                              │
│ OpenXR                       │
│ Tracking                     │
│ Decoder                      │
│ Frame Scheduler              │
│ Reprojection                 │
│ Presentation                 │
└──────────────────────────────┘
```

---

# 6. Dominios principales

La arquitectura se divide inicialmente en:

```text
Core
Protocol
Timing
Transport
Media
XR Runtime
Telemetry
```

Y posteriormente:

```text
Adaptive Flow
Warp / Reprojection
Scaling
```

---

# 7. Core

El core contiene conceptos compartidos.

No debe depender directamente de:

```text
SteamVR
OpenXR
Android
NVENC
AMF
MediaCodec
Tokio
GUI
```

Contiene tipos como:

```text
SessionId
FrameId
Timestamp
Pose
ControllerState
FrameMetadata
Capabilities
StreamConfiguration
```

Ejemplo:

```rust
pub struct FrameId(pub u64);

pub struct Timestamp {
    pub nanos: u64,
}
```

---

# 8. Protocol

El protocolo define qué significan los mensajes.

No define cómo se transmiten.

```text
Protocol != Transport
```

Ejemplo:

```rust
enum ControlMessage {
    ClientHello(ClientHello),
    ServerHello(ServerHello),
    StartStream(StartStream),
    StopStream,
    Recenter,
}
```

Tracking:

```rust
struct TrackingPacket {
    sequence: u32,
    timestamp: Timestamp,
    head: Pose,
    left_controller: Option<Pose>,
    right_controller: Option<Pose>,
}
```

---

# 9. Canales lógicos

Inicialmente:

```text
CONTROL
TRACKING
VIDEO
TELEMETRY
```

Posteriormente:

```text
AUDIO
HAPTICS
```

## CONTROL

Fiable.

```text
connect
disconnect
capabilities
codec negotiation
resolution
refresh rate
settings
```

## TRACKING

Realtime.

```text
HMD pose
controller pose
buttons
velocities
```

Semántica:

```text
latest-state-wins
```

## VIDEO

Realtime.

Debe evitar backlog.

## TELEMETRY

Baja prioridad.

Nunca debe bloquear rutas realtime.

---

# 10. Transport

Interfaz conceptual:

```rust
pub trait RealtimeTransport {
    fn try_send(
        &self,
        packet: RealtimePacket,
    ) -> Result<(), TransportError>;
}
```

```rust
pub trait ReliableTransport {
    async fn send(
        &self,
        message: ControlMessage,
    ) -> Result<(), TransportError>;
}
```

Implementaciones posibles:

```text
UdpTransport
QuicTransport
FutureTransport
```

El resto del sistema no debe conocer cuál transporte está activo.

---

# 11. Packetizer separado del transporte

Pipeline correcto:

```text
EncodedFrame
     ↓
Packetizer
     ↓
VideoPacket
     ↓
Transport
```

Evitar:

```text
Encoder
→ UDP directamente
```

Esto permite modificar:

```text
MTU
fragmentation
FEC
packet grouping
sequence numbers
```

sin tocar el codec.

---

# 12. Header conceptual de video

```text
protocol_version
session_id
frame_id
packet_index
packet_count
timestamp
flags
payload
```

Flags posibles:

```text
KEYFRAME
END_OF_FRAME
FEC
CONFIG
```

Nunca depender únicamente del orden de llegada.

---

# 13. Sequence numbers por canal

Separar:

```text
tracking_sequence
video_sequence
audio_sequence
control_sequence
```

Ejemplo tracking:

```text
500
501
499
```

El paquete 499 puede descartarse inmediatamente.

---

# 14. FrameId global por frame

Cada frame recibe un identificador cuando entra al pipeline.

Ejemplo:

```text
FrameId 85472
```

Ese mismo ID debe sobrevivir:

```text
capture
encode
packetize
network
decode
reprojection
presentation
```

Esto permite reconstruir toda la historia del frame.

---

# 15. Timing

El módulo de timing administra:

```text
PC monotonic clock
Quest monotonic clock
clock offset
RTT
clock drift
predicted display time
tracking timestamp
frame age
```

Nunca usar reloj de pared como reloj principal para realtime.

Usar relojes monotónicos.

---

# 16. Clock synchronization

Flujo conceptual:

```text
Quest sends T1
        ↓
PC receives T2

PC sends T3
        ↓
Quest receives T4
```

Permite estimar:

```text
RTT
offset
```

Posteriormente:

```text
drift estimation
weighted filtering
outlier rejection
Kalman filtering
```

solo si los benchmarks justifican la complejidad.

---

# 17. Quest gobierna el display timing

La Quest conoce mejor el tiempo esperado de presentación.

Conceptualmente:

```text
Quest:
predicted_display_time = T

Quest → PC:
render/predict for T
```

PC:

```text
current pose
+
velocity
+
display target
↓
pose prediction
```

---

# 18. Pipeline de tracking

```text
OpenXR
 ↓
TrackingSampler
 ↓
PoseNormalizer
 ↓
Protocol
 ↓
Transport
 ↓
PC
 ↓
Runtime Adapter
 ↓
Active PCXR Runtime
```

El runtime puede ser:

```text
SteamVR
OpenXR Runtime
Monado
otro backend
```

---

# 19. Runtime Adapter

Este será uno de los componentes centrales para soportar SteamVR opcionalmente.

Interfaz conceptual:

```rust
pub trait PcVrRuntime {
    fn initialize(&mut self) -> Result<()>;

    fn submit_head_pose(
        &mut self,
        pose: Pose,
    ) -> Result<()>;

    fn submit_controller_pose(
        &mut self,
        controller: ControllerId,
        pose: Pose,
    ) -> Result<()>;

    fn acquire_frame(
        &mut self,
    ) -> Result<RuntimeFrame>;
}
```

Backends:

```text
SteamVrRuntime
OpenXrRuntime
MonadoRuntime
MockRuntime
FutureCustomRuntime
```

---

# 20. MockRuntime

Debe existir un backend falso desde temprano.

```text
MockRuntime
```

Permitirá probar:

```text
tracking
frame acquisition
timing
network
telemetry
```

sin SteamVR ni OpenXR real en PC.

Esto reduce considerablemente la complejidad de debugging.

---

# 21. Pipeline de video del servidor

```text
PCXR Runtime
 ↓
Runtime Adapter
 ↓
Frame Acquisition
 ↓
GPU Frame
 ↓
Encoder
 ↓
EncodedFrame
 ↓
Packetizer
 ↓
Transport TX
```

SteamVR no aparece dentro del pipeline genérico.

Solo aparece detrás del Runtime Adapter.

---

# 22. Pipeline del Quest

```text
Transport RX
 ↓
FrameAssembler
 ↓
EncodedFrame
 ↓
Hardware Decoder
 ↓
Decoded Texture
 ↓
Optional Scaling
 ↓
Optional Warp
 ↓
OpenXR Submission
 ↓
Display
```

Scaling y Warp deben ser opcionales.

---

# 23. GPU frame abstraction

Meta futura:

```text
Runtime
 ↓
GPU memory
 ↓
Encoder
```

Evitar:

```text
GPU
↓
CPU RAM
↓
GPU
```

Zero-copy será una prioridad de optimización.

---

# 24. Media

Responsabilidades:

```text
codec abstractions
frame metadata
packetization
frame assembly
decoder interaction
```

No debe contener implementación directa de networking.

---

# 25. Encoder abstraction

```rust
pub trait VideoEncoder {
    fn configure(
        &mut self,
        config: EncoderConfig,
    ) -> Result<()>;

    fn encode(
        &mut self,
        frame: GpuFrame,
        metadata: FrameMetadata,
    ) -> Result<EncodedFrame>;
}
```

Backends futuros:

```text
NVENC
AMF
Intel
Software
```

---

# 26. Decoder abstraction

```rust
pub trait VideoDecoder {
    fn configure(
        &mut self,
        config: DecoderConfig,
    ) -> Result<()>;

    fn submit(
        &mut self,
        frame: EncodedFrame,
    ) -> Result<()>;
}
```

Quest:

```text
MediaCodecDecoder
```

---

# 27. XR integrations

Separar:

```text
pc-runtime abstraction
quest-openxr
steamvr-backend
openxr-pc-backend
monado-backend
```

Esto evita que SteamVR contamine el resto de la arquitectura.

---

# 28. Workspace propuesto

Debido a que el nombre comercial aún no está decidido, se recomienda usar nombres técnicos neutrales.

```text
project-strawberry/
│
├── Cargo.toml
├── rust-toolchain.toml
├── AGENTS.md
├── README.md
│
├── docs/
│   ├── ARCHITECTURE.md
│   ├── PROTOCOL.md
│   ├── TIMING.md
│   ├── NETWORKING.md
│   ├── LATENCY.md
│   ├── adr/
│   └── rfc/
│
├── crates/
│   ├── pcvr-core/
│   ├── pcvr-protocol/
│   ├── pcvr-timing/
│   ├── pcvr-telemetry/
│   ├── pcvr-transport/
│   ├── pcvr-packet/
│   ├── pcvr-media/
│   ├── pcvr-codec/
│   ├── pcvr-runtime/
│   ├── pcvr-openxr-client/
│   ├── pcvr-steamvr/
│   ├── pcvr-openxr-runtime/
│   ├── pcvr-monado/
│   ├── pcvr-flow/
│   ├── pcvr-warp/
│   └── pcvr-scale/
│
├── apps/
│   ├── pcvr-server/
│   └── quest-client/
│
├── labs/
│   ├── network-lab/
│   ├── latency-lab/
│   ├── codec-lab/
│   └── timing-lab/
│
├── tools/
│   ├── trace-viewer/
│   ├── packet-inspector/
│   └── benchmark-runner/
│
└── tests/
    ├── integration/
    ├── network/
    └── soak/
```

Cuando se elija la marca comercial, la UI, ejecutables y producto pueden adoptar el nombre definitivo sin necesidad de renombrar toda la arquitectura interna.

---

# 29. Apps vs crates

Los crates contienen capacidades.

Las apps ensamblan esas capacidades.

Ejemplo servidor:

```rust
fn main() {
    initialize_logging();
    initialize_runtime();
    initialize_network();
    initialize_encoder();

    run_server();
}
```

La lógica debe permanecer en crates.

---

# 30. Threads del PC

Conceptualmente:

```text
Control / async runtime
Runtime adapter
Tracking RX
Encoder
Network TX
Telemetry collector
```

No crear threads solo porque aparezcan en el diagrama.

Primero medir.

---

# 31. Threads del Quest

Conceptualmente:

```text
Android/OpenXR lifecycle
Tracking
Network RX
Decoder
Frame presentation
Telemetry
```

La implementación final dependerá de profiling.

---

# 32. Comunicación entre threads

Regla:

```text
bounded by default
```

Evitar:

```text
unbounded queues
```

Tracking puede usar:

```text
LatestValue<Pose>
```

en lugar de:

```text
Queue<Pose>
```

---

# 33. Semánticas de buffer

## Queue

Todos los elementos importan.

Útil:

```text
control
```

## Latest value

Solo importa el valor más reciente.

Útil:

```text
tracking
statistics snapshot
```

## Bounded dropping queue

Mantener los elementos recientes y descartar antiguos.

Útil:

```text
realtime media pipeline
```

---

# 34. Error handling

Evitar `.unwrap()` en runtime de producción salvo invariantes justificadas.

Errores:

```text
NetworkError
CodecError
RuntimeError
ProtocolError
TimingError
```

Clasificación:

```text
Recoverable
SessionFatal
ProcessFatal
```

Ejemplos:

```text
packet corrupto
→ Recoverable

cliente desconectado
→ SessionFatal

fallo al inicializar GPU
→ ProcessFatal
```

---

# 35. Session architecture

```rust
struct Session {
    id: SessionId,
    capabilities: Capabilities,
    timing: TimingState,
    transport: TransportHandle,
    runtime: RuntimeHandle,
    stream: StreamState,
}
```

Nunca depender de variables globales para representar una conexión.

---

# 36. Estado de sesión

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
Disconnecting
    ↓
Disconnected
```

Recuperación:

```text
Streaming
    ↓
Recovering
    ↓
Streaming
```

---

# 37. Capability negotiation

Quest informa:

```text
refresh rates
supported codecs
resolution
decoder capabilities
tracking capabilities
optional XR extensions
```

PC informa:

```text
GPU
encoder capabilities
runtime backend
available codecs
stream limits
```

Negociación:

```text
CapabilityNegotiator
```

Nunca codificar hardware concreto dentro del core.

Preferir:

```text
capabilities.supports_av1
```

sobre:

```text
device == Quest3
```

---

# 38. Telemetry / Trace

Eventos realtime muy ligeros:

```text
FrameCaptured
EncodeStart
EncodeEnd
Packetized
NetworkSend
NetworkReceive
DecodeStart
DecodeEnd
WarpStart
WarpEnd
Presented
```

El thread realtime no escribe directamente a disco.

```text
Realtime Thread
      ↓
Trace Event
      ↓
Bounded Channel
      ↓
Telemetry Worker
```

Si telemetry se satura:

```text
drop telemetry
```

antes que:

```text
delay VR
```

---

# 39. Adaptive Flow

Futuro controlador adaptativo:

```text
MetricsSnapshot
       ↓
Adaptive Controller
       ↓
StreamPolicy
```

Puede modificar:

```text
bitrate
resolution
codec parameters
frame pacing
packet strategy
```

Debe incorporar:

```text
hysteresis
cooldown
stability
```

para evitar oscilaciones.

---

# 40. Warp / Reprojection

Entrada conceptual:

```text
DecodedTexture
LatestPose
OriginalPose
Depth(optional)
Motion(optional)
PredictedDisplayTime
```

Salida:

```text
CorrectedTexture
```

Debe poder desactivarse completamente.

---

# 41. Scaling

Pipeline:

```text
DecodedTexture
      ↓
Scale Backend
      ↓
OutputTexture
```

Backends posibles:

```text
None
Bilinear
Spatial
Temporal
ML
```

Ninguno debe requerir cambios del protocolo base.

---

# 42. Pipeline avanzado futuro

```text
                             PC

Application
 ↓
Active XR Runtime
 ↓
Runtime Adapter
 ↓
Frame Acquisition
 ↓
Encoder
 ↓
Packetizer
 ↓
Transport
 ↓↓↓
                  Wi-Fi
 ↓↓↓
                           QUEST

Transport
 ↓
FrameAssembler
 ↓
Decoder
 ↓
Optional Scaling
 ↓
Optional Warp
 ↓
OpenXR
 ↓
Display
```

Tracking:

```text
Quest Tracking
      ↓
Transport
      ↓
PC
      ↓
Pose Prediction
      ↓
Runtime Adapter
      ↓
Active XR Runtime
```

---

# 43. Dependencias permitidas

Conceptualmente:

```text
apps
 ↓
platform integrations
 ↓
services
 ↓
protocol/core
```

Nunca hacia arriba.

---

# 44. Dependencias prohibidas

```text
pcvr-core        → SteamVR      FORBIDDEN
pcvr-core        → OpenXR       FORBIDDEN
pcvr-protocol    → Tokio        FORBIDDEN
pcvr-protocol    → Android      FORBIDDEN
pcvr-transport   → SteamVR      FORBIDDEN
pcvr-transport   → OpenXR       FORBIDDEN
pcvr-codec       → network      FORBIDDEN
pcvr-timing      → GUI          FORBIDDEN
pcvr-warp        → server       FORBIDDEN
pcvr-scale       → server       FORBIDDEN
```

SteamVR solo puede entrar mediante:

```text
pcvr-runtime
        ↓
pcvr-steamvr
```

---

# 45. Runtime selection

El servidor debe permitir seleccionar el backend.

Ejemplo futuro:

```text
Runtime:
[ Auto       ]
[ SteamVR    ]
[ OpenXR     ]
[ Monado     ]
```

También desde CLI:

```text
--runtime auto
--runtime steamvr
--runtime openxr
--runtime monado
```

`auto` intentará detectar un runtime compatible según reglas definidas.

---

# 46. Primer código real

Primera implementación:

```text
pcvr-core
pcvr-protocol
pcvr-timing
pcvr-runtime
network-lab
```

Agregar:

```text
MockRuntime
```

Prueba:

```text
PC A
 ↓
ClientHello
 ↓
PC B

PC B
 ↓
ServerHello
 ↓
PC A
```

Luego:

```text
ClockSync
```

Luego:

```text
Fake Tracking
```

Luego Quest real.

---

# 47. Orden de integración de runtimes

## Stage 1

```text
MockRuntime
```

Para pruebas.

## Stage 2

```text
SteamVrRuntime
```

Porque ofrece un camino práctico para lograr el primer PCVR funcional.

## Stage 3

```text
OpenXR Runtime Backend
```

Para reducir dependencia de SteamVR.

## Stage 4

```text
Monado Backend
```

Especialmente interesante para Linux y experimentación.

## Stage 5

```text
Custom OpenXR Runtime
```

Solo si existe una justificación técnica fuerte.

---

# 48. Regla de independencia de SteamVR

Agregar a `AGENTS.md`:

```markdown
## Runtime independence

SteamVR is an optional backend.

No protocol, transport, timing, media, telemetry,
Quest client or core component may depend directly
on SteamVR/OpenVR.

SteamVR-specific code must remain isolated behind
the PcVrRuntime abstraction.

Every runtime-independent feature must remain testable
through MockRuntime.

Adding a SteamVR-specific workaround to core code
requires an ADR and architecture review.
```

---

# 49. Nombre comercial pendiente

El proyecto no debe comprometer su arquitectura con una marca todavía no decidida.

Nombre temporal:

```text
Project Strawberry
```

Opciones de marca todavía abiertas:

```text
strawberry-related
snail-related
caracol-related
Rust-related
hybrid names
```

Los crates técnicos utilizarán nombres neutrales:

```text
pcvr-core
pcvr-protocol
pcvr-runtime
pcvr-timing
```

Esto permite que el producto posteriormente pueda llamarse:

```text
<Brand Name>
```

sin renombrar cientos de módulos internos.

---

# 50. Resumen arquitectónico

```text
                        PROJECT STRAWBERRY
                       Product Name: TBD

                              APPS
                     ┌─────────┴─────────┐
                     │                   │
                PC Server          Quest Client
                     │                   │
              Runtime Adapter          OpenXR
            ┌────────┼────────┐          │
            │        │        │          │
         SteamVR   OpenXR   Monado       │
            │        │        │          │
            └────────┼────────┘          │
                     │                   │
                   Media              Decoder
                     │                   │
                 Transport ───────── Transport
                     │                   │
                 Protocol ────────── Protocol
                      \                 /
                       \               /
                         Core / Timing
                              │
                           Telemetry

Future:
    Adaptive Flow
    Warp / Reprojection
    Scaling
```

La arquitectura deberá mantenerse independiente del runtime específico.

SteamVR será compatible, pero **nunca obligatorio**.

El objetivo a largo plazo es que el mismo servidor y cliente puedan trabajar con distintos runtimes XR sin modificar el protocolo, transporte, timing, codecs o cliente Quest.

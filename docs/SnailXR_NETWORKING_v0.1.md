# SnailXR
## NETWORKING.md
### Arquitectura de red y transporte v0.1

> **Estado:** Borrador técnico inicial  
> **Proyecto:** SnailXR  
> **Objetivo:** Definir cómo SnailXR transportará tracking, video, audio, control y telemetría entre PC y visor con prioridad en baja latencia, estabilidad, pérdida controlada y facilidad de medición.

---

# 1. Objetivo principal

La red de SnailXR no debe tratarse como una simple capa para "enviar datos".

Debe estar diseñada específicamente para tráfico XR en tiempo real.

El sistema debe manejar simultáneamente:

```text
tracking
video
audio
haptics
control
telemetry
```

Cada tipo de tráfico tiene prioridades, tolerancias y semánticas diferentes.

---

# 2. Principio central

> No todos los paquetes tienen el mismo valor.

Ejemplo:

```text
tracking viejo
→ casi inútil

video viejo
→ puede aumentar latencia

control perdido
→ puede romper sesión

telemetría perdida
→ normalmente aceptable
```

Por eso SnailXR debe tratar cada canal de manera distinta.

---

# 3. Objetivos de networking

Prioridades:

```text
latencia baja
jitter bajo
evitar backlog
tolerancia a pérdida
recovery rápido
bajo overhead
medición precisa
independencia del transporte
```

---

# 4. Arquitectura general

```text
Application / Runtime
        ↓
Protocol Messages
        ↓
Channel Router
        ↓
Transport Abstraction
        ↓
Packet Scheduler
        ↓
Socket / Network Backend
        ↓
Wi-Fi / LAN
```

En recepción:

```text
Socket
 ↓
Packet Parser
 ↓
Channel Router
 ↓
Protocol Decoder
 ↓
Subsystem
```

---

# 5. Separación Protocol / Transport / Network Backend

Diferenciar:

```text
Protocol
→ significado del mensaje

Transport
→ garantías y semántica de entrega

Network Backend
→ implementación concreta de socket/conexión
```

Ejemplo:

```text
TrackingPacket
```

puede pasar por:

```text
RealtimeTransport
```

implementado mediante:

```text
UDP
QUIC Datagram
otro backend futuro
```

---

# 6. Canales de red

Canales lógicos iniciales:

```text
CONTROL
TRACKING
VIDEO
AUDIO
HAPTICS
TELEMETRY
```

Cada canal debe tener:

```text
priority
reliability policy
ordering policy
drop policy
buffer policy
metrics
```

---

# 7. CONTROL

Propiedades:

```text
reliable
ordered
low bandwidth
low frequency
```

Ejemplos:

```text
ClientHello
ServerHello
StreamStart
StreamStop
Recenter
CodecConfig
KeyframeRequest
Disconnect
```

La pérdida de control debe recuperarse.

---

# 8. TRACKING

Propiedades:

```text
unreliable
unordered acceptable
latest-state-wins
very latency sensitive
small packets
high frequency
```

Un paquete viejo se descarta.

No retransmitir tracking antiguo.

---

# 9. VIDEO

Propiedades:

```text
high bandwidth
latency sensitive
frame-based
partial loss possible
bounded buffering
```

El video puede requerir:

```text
packetization
frame assembly
keyframe recovery
optional FEC
selective retransmission
```

---

# 10. AUDIO

Propiedades:

```text
continuous
sequenced
small jitter buffer allowed
loss concealment possible
```

No debe bloquear video ni tracking.

---

# 11. HAPTICS

Propiedades:

```text
small
low bandwidth
latency sensitive
event based
```

Algunos comandos viejos pueden descartarse si ya expiraron.

---

# 12. TELEMETRY

Propiedades:

```text
low priority
droppable
aggregated
```

Nunca debe competir con tráfico realtime.

---

# 13. Transport abstraction

Interfaz conceptual:

```rust
pub trait RealtimeTransport {
    fn try_send(
        &self,
        channel: RealtimeChannel,
        payload: &[u8],
    ) -> Result<SendStatus, TransportError>;
}
```

Para control:

```rust
pub trait ReliableTransport {
    async fn send_control(
        &self,
        payload: &[u8],
    ) -> Result<(), TransportError>;
}
```

---

# 14. Posibles transportes

Inicialmente investigar:

```text
UDP
QUIC Datagram
```

Futuro:

```text
custom UDP protocol
RTP-like transport
other experimental transports
```

La elección debe basarse en benchmarks.

---

# 15. UDP como baseline

UDP ofrece:

```text
bajo overhead
control directo
sin retransmisión automática
sin head-of-line blocking por diseño
```

Pero exige implementar:

```text
packet loss handling
sequence numbers
reordering
session management
recovery
security
```

---

# 16. QUIC Datagram como alternativa

Puede ofrecer:

```text
encryption
connection management
reliable streams
unreliable datagrams
```

Ventajas potenciales:

```text
control fiable + datagram realtime
mejor manejo de sesión
seguridad integrada
```

Debe medirse su overhead real.

---

# 17. Regla de elección

No decidir:

```text
UDP es más rápido
```

o:

```text
QUIC es mejor
```

sin benchmark.

Comparar:

```text
RTT
jitter
CPU usage
packet overhead
packet loss behavior
recovery
throughput
implementation complexity
```

---

# 18. Network Lab

Crear:

```text
labs/network-lab/
```

Objetivos:

```text
UDP benchmark
QUIC benchmark
packet loss simulation
jitter simulation
bandwidth saturation
reordering
burst loss
```

---

# 19. Packet Scheduler

No enviar paquetes únicamente en orden de llegada.

Debe existir un scheduler lógico.

Prioridad inicial:

```text
1. tracking
2. critical control
3. video
4. audio
5. haptics
6. telemetry
```

La prioridad final debe validarse.

---

# 20. Priority inversion

Evitar:

```text
large telemetry packet
↓
tracking waits behind it
```

Los canales críticos deben poder adelantarse.

---

# 21. Packet size

No asumir una MTU fija.

Punto de partida:

```text
~1200 byte payload
```

Motivos:

```text
evitar fragmentación IP
compatibilidad con distintos paths
alinearse con datagrams conservadores
```

Debe medirse.

---

# 22. Fragmentación

La fragmentación debe hacerse a nivel de aplicación.

Correcto:

```text
EncodedFrame
 ↓
Packetizer
 ↓
VideoPacket[]
```

Evitar depender de:

```text
IP fragmentation
```

---

# 23. Video packet fields

Cada paquete de video debe conocer:

```text
session
frame_id
sequence
packet_index
packet_count
flags
timestamp
payload length
```

---

# 24. Sequence numbers

Mantener contadores separados:

```text
tracking_sequence
video_sequence
audio_sequence
control_sequence
```

Esto permite métricas por canal.

---

# 25. Reordering

En recepción:

```text
packet sequence < latest accepted sequence
```

puede indicar:

```text
late packet
reordered packet
duplicate
```

La política depende del canal.

---

# 26. Política de tracking reorder

Tracking:

```text
old packet
→ drop immediately
```

No reordenar tracking esperando paquetes faltantes.

---

# 27. Política de video reorder

Video puede necesitar esperar brevemente paquetes faltantes si todavía existe tiempo suficiente antes del deadline.

Pero:

```text
wait forever
```

está prohibido.

---

# 28. Deadline-aware networking

Toda decisión de video debe considerar:

```text
target_display_time
estimated_decode_time
current_time
```

Si un frame ya llegará tarde:

```text
drop remaining packets/frame
```

---

# 29. Backpressure

Cuando el sender no pueda enviar al ritmo requerido:

```text
do not grow memory indefinitely
```

Opciones:

```text
drop old video frame
drop telemetry
replace tracking state
reduce bitrate
reduce resolution
```

---

# 30. Cola de tracking

Preferir:

```text
LatestValue<TrackingState>
```

a:

```text
Queue<TrackingState>
```

---

# 31. Cola de video

Preferir:

```text
bounded dropping queue
```

Ejemplo:

```text
capacity = 2 or 3 frames
```

El tamaño real debe medirse.

---

# 32. Cola de control

Control sí puede usar:

```text
bounded reliable queue
```

porque los mensajes importan.

---

# 33. Cola de telemetría

Muy pequeña.

Si se satura:

```text
drop oldest telemetry
```

---

# 34. Traffic shaping

SnailXR debe poder evitar que video consuma todo el ancho de banda.

Ejemplo futuro:

```text
reserve capacity for tracking/control
```

---

# 35. Bandwidth budget

El bitrate de video debe dejar margen para:

```text
tracking
audio
control
protocol overhead
recovery
```

No usar:

```text
100% theoretical Wi-Fi throughput
```

---

# 36. Available bandwidth estimation

SnailFlow podrá estimar:

```text
current throughput
packet delay
loss
queue growth
RTT changes
```

para inferir congestión.

---

# 37. Congestion signals

Ejemplos:

```text
rising RTT
rising jitter
packet loss
socket queue growth
send failures
deadline misses
```

---

# 38. SnailFlow integration

Networking expondrá métricas.

```text
NetworkMetrics
      ↓
SnailFlow
      ↓
StreamPolicy
```

Puede ajustar:

```text
bitrate
resolution
packet pacing
FEC
frame rate
```

---

# 39. Bitrate adaptation

No reaccionar de forma agresiva a una sola muestra.

Usar:

```text
window
hysteresis
cooldown
confidence
```

---

# 40. Recovery from congestion

Ejemplo conceptual:

```text
loss increases
↓
bitrate reduced
↓
observe
↓
stability returns
↓
slowly increase
```

---

# 41. Packet pacing

Enviar todos los paquetes de un frame de golpe puede generar burst.

Se debe investigar:

```text
burst send
paced send
hybrid send
```

Comparar:

```text
latency
jitter
packet loss
Wi-Fi behavior
```

---

# 42. Wi-Fi considerations

SnailXR debe asumir que Wi-Fi es variable.

Factores:

```text
channel congestion
interference
signal quality
router load
distance
other devices
```

No asumir red ideal.

---

# 43. LAN support

El mismo protocolo debe funcionar mediante:

```text
Ethernet
```

para:

```text
baseline testing
debugging
latency comparison
```

---

# 44. USB future support

USB streaming podría existir en el futuro.

Pero no debe afectar el diseño base.

```text
Transport abstraction
```

debe permitir agregarlo como backend.

---

# 45. Discovery

Separado del realtime.

Opciones:

```text
mDNS
broadcast
multicast
manual IP
QR pairing
```

---

# 46. Pairing

El pairing debe asociar:

```text
PC identity
Quest identity
session trust
```

No confundir:

```text
discovery
```

con:

```text
authentication
```

---

# 47. Session connection

Flujo:

```text
discover
↓
connect
↓
authenticate
↓
handshake
↓
clock sync
↓
ready
↓
stream
```

---

# 48. Session timeout

Debe existir:

```text
heartbeat timeout
control timeout
realtime timeout
```

La lógica debe distinguir:

```text
temporary packet loss
```

de:

```text
peer disconnected
```

---

# 49. Heartbeat

Los heartbeats no deben ser excesivos.

Objetivo:

```text
detect dead peer
measure health
```

No sustituir el clock sync.

---

# 50. Connection recovery

Si la red se corta brevemente:

```text
Streaming
↓
Recovering
↓
Streaming
```

sin reiniciar toda la aplicación si es posible.

---

# 51. Recovery strategy

Durante recuperación:

```text
pause video
keep/rebuild control channel
resync clock
reset decoder if necessary
request keyframe
resume
```

---

# 52. Keyframe recovery

Cuando el cliente pierde sincronización:

```text
KeyframeRequest
```

El servidor debe poder priorizar ese evento.

---

# 53. Retransmisión selectiva

Posible para video si:

```text
packet missing
AND
deadline allows
```

No usar retransmisión automática de todos los paquetes.

---

# 54. Retransmission decision

Conceptualmente:

```text
remaining_time_to_deadline
>
estimated_round_trip_recovery_time
```

Si no:

```text
drop frame
```

---

# 55. FEC

FEC será experimental.

Puede ayudar en:

```text
low packet loss
bursty loss
Wi-Fi interference
```

Pero añade:

```text
bandwidth
encoding cost
decoding cost
latency
```

---

# 56. FEC profiles

Futuro:

```text
Off
Light
Medium
Adaptive
```

No implementar todavía perfiles complejos.

---

# 57. FEC metrics

Medir:

```text
packets recovered
extra bandwidth
recovery latency
CPU usage
missed deadlines
```

---

# 58. Audio networking

Debe tener:

```text
sequence
timestamp
small jitter buffer
loss concealment strategy
```

No compartir buffering con video.

---

# 59. Haptics networking

Los comandos deben incluir:

```text
start_time
duration
controller id
```

Si llegan tarde:

```text
drop or shorten
```

según política.

---

# 60. Telemetry aggregation

En lugar de enviar cada evento:

```text
aggregate
↓
TelemetrySnapshot
```

Ejemplo:

```text
cada 100–500 ms
```

La frecuencia final debe medirse.

---

# 61. Per-channel metrics

Mantener:

```text
packets sent
packets received
bytes sent
bytes received
loss
duplicates
reordered
send failures
queue depth
```

por canal.

---

# 62. RTT

RTT puede medirse mediante:

```text
clock sync
heartbeat
control ping
```

Debe definirse cuál métrica es usada para cada decisión.

---

# 63. Jitter

Registrar variación temporal de llegada.

No confundir con:

```text
packet loss
RTT
```

---

# 64. Packet loss

Reportar:

```text
loss percentage
loss ppm
burst loss
per-channel loss
```

---

# 65. Burst loss

Especialmente importante en Wi-Fi.

Registrar:

```text
max consecutive lost packets
average burst length
```

---

# 66. Send queue monitoring

Si el socket empieza a acumular:

```text
send queue growing
```

eso es una señal de congestión.

---

# 67. Socket buffers

No asumir que:

```text
bigger buffer = better
```

Buffers grandes pueden ocultar congestión y aumentar latencia.

Debe benchmarkearse.

---

# 68. Bufferbloat

SnailXR debe detectar situaciones donde:

```text
throughput okay
but RTT rising
```

Esto puede indicar bufferbloat.

---

# 69. DSCP / QoS

Posible investigación:

```text
DSCP markings
platform QoS APIs
```

Pero no asumir que routers respetarán estas marcas.

No requisito MVP.

---

# 70. Thread model

Posible:

```text
Network RX thread
Network TX thread
Control async runtime
```

Pero no fijarlo de forma rígida.

Benchmark primero.

---

# 71. Network RX

Responsabilidades:

```text
receive
timestamp
validate
classify channel
enqueue/replace
```

No hacer:

```text
heavy decode
disk I/O
UI updates
```

---

# 72. Network TX

Responsabilidades:

```text
select packets
apply priority
send
timestamp
record result
```

---

# 73. Batching

Posible optimización:

```text
sendmmsg
recvmmsg
platform equivalents
```

Pero batching excesivo puede aumentar latencia.

Debe medirse.

---

# 74. Zero-copy goals

Objetivo:

```text
encoded frame buffer
↓
packet views
↓
network send
```

sin copiar payload innecesariamente.

---

# 75. Buffer pool

Futuro:

```text
preallocated packet buffers
reusable frame buffers
```

para reducir allocations.

---

# 76. Memory allocation policy

Hot paths deben minimizar:

```text
heap allocation
vector growth
temporary copies
formatting
```

---

# 77. Parser safety

Todo paquete entrante debe validar:

```text
magic
version
length
channel
session
message type
bounds
```

antes de procesar payload.

---

# 78. Invalid packet policy

Paquete inválido:

```text
drop
record metric
continue
```

No provocar crash.

---

# 79. Malformed packet rate

Si llegan demasiados paquetes inválidos:

```text
possible corruption
possible incompatible client
possible attack
```

Puede escalarse a cierre de sesión.

---

# 80. Security

La versión comercial debe incluir:

```text
authentication
encryption
replay protection
pairing
```

No diseñar la red como si siempre fuera confiable.

---

# 81. Encryption overhead

Debe medirse.

La seguridad no se elimina por latencia, pero se debe seleccionar una solución apropiada.

---

# 82. Replay protection

Usar:

```text
session id
sequence
timestamp
```

y mecanismos del transporte cuando estén disponibles.

---

# 83. NAT / internet

SnailXR v0.1 estará orientado a:

```text
local network
```

No optimizar inicialmente para streaming remoto por internet.

---

# 84. Internet streaming

Futuro:

```text
NAT traversal
relay
WAN congestion control
higher latency prediction
security hardening
```

No debe contaminar el MVP LAN.

---

# 85. IPv4 / IPv6

La arquitectura debe permitir ambos.

No hardcodear IPv4 donde no sea necesario.

---

# 86. Address abstraction

Usar tipos que permitan:

```text
IPv4
IPv6
```

sin bifurcar el protocolo.

---

# 87. Multi-client

No requisito MVP.

La arquitectura de sesión debe permitir en futuro:

```text
multiple clients
```

pero optimizar inicialmente para:

```text
1 PC ↔ 1 Quest
```

---

# 88. Multi-interface

El PC puede tener:

```text
Ethernet
Wi-Fi
VPN
virtual adapters
```

Discovery debe poder filtrar correctamente.

---

# 89. Interface selection

Futuro:

```text
Auto
Ethernet
Wi-Fi
Manual
```

---

# 90. Network diagnostics

La UI futura debe poder mostrar:

```text
current transport
local IP
remote IP
RTT
jitter
packet loss
bitrate
queue depth
throughput
```

---

# 91. Recommended network warning

Futuro:

```text
2.4 GHz detected
weak signal
high jitter
high loss
bufferbloat suspected
```

La UI puede recomendar mejoras.

---

# 92. Network profiles

Posibles perfiles futuros:

```text
Low Latency
Balanced
High Quality
Custom
```

Pero deben traducirse a políticas medibles.

---

# 93. SnailTrace integration

Cada packet event puede registrar:

```text
channel
sequence
frame_id
size
send time
receive time
drop reason
```

---

# 94. Drop reasons

Ejemplos:

```text
OldTracking
FrameExpired
QueueFull
InvalidPacket
WrongSession
Duplicate
UnsupportedVersion
TransportFailure
```

---

# 95. Network timeline

SnailTrace debería poder reconstruir:

```text
Frame 200
packet 0 sent
packet 1 sent
packet 2 lost
packet 3 received
frame dropped
reason: missing packet before deadline
```

---

# 96. Packet inspector

Crear herramienta:

```text
tools/packet-inspector/
```

Funciones:

```text
read packet headers
inspect sequence
inspect frame ids
detect reordering
show loss
```

---

# 97. Capture format

Posible:

```text
.snailcap
```

Puede almacenar:

```text
timestamp
direction
channel
header
payload length
optional payload
```

---

# 98. Privacy

Por defecto:

```text
do not capture raw video payload
```

salvo modo explícito de debugging.

---

# 99. Network simulation

Debe poder simular:

```text
1 ms latency
5 ms latency
10 ms latency
20 ms latency

0%
0.1%
1%
3%
10% loss

jitter
reordering
duplication
burst loss
bandwidth limits
```

---

# 100. Linux testing

Puede utilizarse tooling del sistema para emular red.

Pero SnailXR también debe tener tests propios independientes de plataforma.

---

# 101. Windows testing

Debe existir equivalente funcional para pruebas.

No hacer que la estrategia de test dependa solo de Linux.

---

# 102. Quest testing

Los benchmarks reales deben ejecutarse en hardware Quest.

No asumir que:

```text
PC-to-PC performance
==
Quest performance
```

---

# 103. Soak tests

Ejemplo:

```text
2 h
8 h
12 h
```

Medir:

```text
memory growth
queue growth
RTT drift
loss accumulation
session stability
```

---

# 104. Network benchmarks

Mínimos:

```text
small packet RTT
tracking packet throughput
video packet throughput
CPU usage
send overhead
receive overhead
loss behavior
reordering behavior
```

---

# 105. UDP vs QUIC benchmark

Matriz:

| Métrica | UDP | QUIC Datagram |
|---|---:|---:|
| RTT | medir | medir |
| Jitter | medir | medir |
| CPU | medir | medir |
| Overhead | medir | medir |
| Loss recovery | custom | medir |
| Security | custom | integrada |
| Complexity | medir | medir |
| Stability | medir | medir |

No decidir por intuición.

---

# 106. Network invariants

```text
tracking queues are never unbounded

telemetry never blocks realtime traffic

video frames are not retransmitted after deadline

old tracking is discarded

packet parsing validates lengths

session identity is checked

sequence numbers are per channel

runtime-specific details do not enter networking core
```

---

# 107. Crate structure

Propuesta:

```text
pcvr-transport/
├── lib.rs
├── realtime.rs
├── reliable.rs
├── scheduler.rs
├── metrics.rs
├── udp.rs
├── quic.rs
└── error.rs
```

Y:

```text
pcvr-packet/
├── header.rs
├── video.rs
├── tracking.rs
├── audio.rs
├── parser.rs
└── builder.rs
```

---

# 108. realtime.rs

Responsable de:

```text
RealtimeTransport trait
channel semantics
send status
```

---

# 109. reliable.rs

Responsable de:

```text
ReliableTransport
control delivery
```

---

# 110. scheduler.rs

Responsable de:

```text
packet priority
deadline awareness
backpressure policy
```

---

# 111. metrics.rs

Responsable de:

```text
RTT
loss
jitter
queue depth
throughput
per-channel counters
```

---

# 112. udp.rs

Debe contener:

```text
UDP socket backend
```

No protocolo de tracking o video.

---

# 113. quic.rs

Debe contener:

```text
QUIC connection backend
streams/datagrams integration
```

sin filtrar detalles al core.

---

# 114. error.rs

Errores:

```text
SocketError
ConnectionLost
WouldBlock
PacketTooLarge
InvalidAddress
TransportClosed
AuthenticationFailed
```

---

# 115. SendStatus

Ejemplo:

```rust
pub enum SendStatus {
    Sent,
    DroppedExpired,
    DroppedBackpressure,
    WouldBlock,
}
```

Esto hace visible cuando se descarta trabajo.

---

# 116. No hidden retries

Los retries deben ser explícitos.

Evitar:

```text
socket backend silently retries realtime packet forever
```

---

# 117. MVP networking

Primera implementación:

```text
UDP transport
control channel simple
tracking channel
heartbeat
clock sync transport
metrics
bounded queues
packet parser
```

Después:

```text
video packetization
frame assembly
loss detection
keyframe request
```

---

# 118. No implementar todavía

Posponer:

```text
complex FEC
internet streaming
NAT traversal
multi-client
QoS tuning
advanced congestion control
USB transport
custom kernel networking
```

---

# 119. Orden de implementación

```text
1. packet header
2. UDP socket wrapper
3. session validation
4. control send/receive
5. tracking send/receive
6. sequence metrics
7. heartbeat
8. RTT/jitter metrics
9. video packetizer
10. frame assembler
11. deadline drops
12. network-lab
13. QUIC experiment
14. adaptive bitrate hooks
```

---

# 120. Definition of Done

Una función de networking no está terminada hasta tener:

```text
documented semantics
queue policy
drop policy
error handling
metrics
tests
packet-loss test
backpressure test
benchmark if hot path
```

---

# 121. Reglas para Codex

Agregar a `AGENTS.md`:

```markdown
## Networking rules

SnailXR networking is realtime-first.

Do not introduce unbounded queues.

Tracking uses latest-state-wins semantics.

Telemetry is always lower priority than tracking,
control, video, and audio.

Do not retransmit expired realtime data.

Video retransmission must consider presentation deadlines.

Do not rely on IP fragmentation.

Protocol types must remain independent of UDP, QUIC,
SteamVR, OpenXR, Android, or UI code.

Every network channel must define:
- reliability
- ordering
- priority
- queue policy
- drop policy
- metrics

Networking changes that affect realtime behavior require:
- tests
- packet-loss simulation
- jitter simulation
- benchmark
- documentation update
```

---

# 122. Diagrama general

```text
                          SNAILXR NETWORKING

QUEST                                                      PC
  │                                                         │
  │ Tracking ───────────────────────────────────────────────>│
  │                                                         │
  │<─────────────────────────────── Control / Haptics ───────│
  │                                                         │
  │<═══════════════════════════════ Video Packets ═══════════│
  │                                                         │
  │<──────────────────────────────────────────── Audio ──────│
  │                                                         │
  │ Telemetry ──────────────────────────────────────────────>│
  │                                                         │

          ┌─────────────────────────────────────┐
          │       Transport Abstraction         │
          │                                     │
          │ UDP / QUIC Datagram / Future        │
          └─────────────────────────────────────┘
```

---

# 123. Filosofía final

SnailXR Networking debe favorecer:

```text
fresh data over perfect delivery
bounded queues over hidden backlog
deadlines over retransmission obsession
measurement over assumptions
channel-specific behavior over one-size-fits-all
transport abstraction over hardcoded sockets
recovery over full restart
```

La red de SnailXR debe diseñarse como parte del sistema de tiempo real, no como una capa genérica de transferencia de datos.

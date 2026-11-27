# SnailXR
## TIMING.md
### Arquitectura temporal y sincronización v0.1

> **Estado:** Borrador técnico inicial  
> **Proyecto:** SnailXR  
> **Objetivo:** Definir cómo SnailXR medirá, sincronizará y utilizará el tiempo entre PC y visor para reducir latencia, evitar drift y presentar cada frame lo más cerca posible de su instante objetivo.

---

# 1. Objetivo principal

En SnailXR, el tiempo no será tratado como un dato secundario.

El sistema debe conocer:

```text
cuándo se tomó una pose
cuándo comenzó un render
cuándo terminó un encode
cuándo salió un paquete
cuándo llegó al visor
cuándo comenzó el decode
cuándo terminó el decode
cuándo se presentó el frame
```

El objetivo es poder reconstruir el recorrido temporal completo de cada frame y decidir si todavía vale la pena procesarlo.

---

# 2. Principio central

> Un frame correcto pero presentado tarde puede ser peor que un frame descartado.

Por ello SnailXR priorizará:

```text
freshness
deadlines
predicted presentation
measured latency
```

sobre:

```text
procesar absolutamente todos los frames
```

---

# 3. Relojes del sistema

SnailXR tendrá al menos dos dominios de reloj:

```text
PC monotonic clock
Quest monotonic clock
```

Ambos son independientes.

Nunca se debe asumir que:

```text
PC time == Quest time
```

---

# 4. No usar reloj de pared

No utilizar como reloj principal:

```text
SystemTime
Unix timestamp
fecha/hora del sistema
```

para sincronización realtime.

Motivos:

```text
puede cambiar
puede ajustarse
puede sincronizarse por NTP
puede retroceder
```

Usar relojes monotónicos.

---

# 5. Tipos temporales

El core debe tener tipos explícitos.

Ejemplo conceptual:

```rust
pub struct TimestampNs(pub u64);

pub struct DurationNs(pub u64);

pub struct FrameId(pub u64);
```

Evitar mezclar:

```text
microseconds
milliseconds
nanoseconds
```

sin conversión explícita.

---

# 6. Unidad base

SnailXR utilizará conceptualmente:

```text
nanoseconds
```

como unidad interna principal.

Razón:

- suficiente precisión;
- fácil conversión;
- compatible con APIs realtime;
- evita trabajar con floats para tiempo crítico.

---

# 7. Tipos de timestamp

No todos los timestamps representan lo mismo.

Se deben distinguir:

```text
LocalTimestamp
RemoteTimestamp
SynchronizedTimestamp
PredictedDisplayTime
```

No deben mezclarse sin una conversión explícita.

---

# 8. Clock domain

Cada timestamp debe tener un dominio conocido.

Ejemplo conceptual:

```rust
pub enum ClockDomain {
    Pc,
    Quest,
    Synchronized,
}
```

Esto ayuda a evitar errores donde un timestamp de Quest se compare directamente con uno de PC.

---

# 9. Sincronización inicial

Flujo base:

```text
Quest sends T1
        ↓
PC receives T2

PC sends T3
        ↓
Quest receives T4
```

Con:

```text
T1 = tiempo Quest de envío
T2 = tiempo PC de recepción
T3 = tiempo PC de envío
T4 = tiempo Quest de recepción
```

---

# 10. RTT estimado

Estimación básica:

```text
RTT = (T4 - T1) - (T3 - T2)
```

Esto intenta descontar el tiempo que el paquete permaneció procesándose en el PC.

---

# 11. Clock offset estimado

Estimación conceptual:

```text
offset ≈ ((T2 - T1) + (T3 - T4)) / 2
```

El signo y la dirección deberán documentarse cuidadosamente en la implementación.

Nunca dejar ambiguo:

```text
offset pc_to_quest
```

vs

```text
offset quest_to_pc
```

---

# 12. Convención obligatoria

Definir una convención única:

```text
quest_time = pc_time + offset_pc_to_quest
```

o equivalente.

La implementación debe usar siempre la misma dirección.

---

# 13. Múltiples muestras

No confiar en una única medición.

Proceso:

```text
sample 1
sample 2
sample 3
...
sample N
```

Luego calcular:

```text
best RTT
median offset
confidence
jitter
```

---

# 14. Rechazo de outliers

Muestras con RTT anormalmente alto deben descartarse.

Ejemplo:

```text
RTT normal:
2.4 ms
2.6 ms
2.5 ms

sample:
19.8 ms
```

No debe afectar fuertemente la estimación del reloj.

---

# 15. ClockSyncState

Ejemplo conceptual:

```rust
pub struct ClockSyncState {
    pub offset_ns: i64,
    pub rtt_ns: u64,
    pub drift_ppm: f64,
    pub confidence: f32,
    pub last_update: TimestampNs,
}
```

---

# 16. Drift

Aunque los relojes estén sincronizados inicialmente, pueden divergir lentamente.

Eso es:

```text
clock drift
```

Por ello SnailXR debe recalibrar periódicamente.

---

# 17. Drift estimation

En fases posteriores:

```text
offset over time
↓
linear regression
↓
drift estimate
```

Ejemplo:

```text
offset +20 µs/min
```

La complejidad adicional solo debe implementarse si existe evidencia medida.

---

# 18. Sincronización continua

Clock sync no es solo handshake.

Debe ejecutarse periódicamente.

Ejemplo conceptual:

```text
session starts
↓
initial sync burst
↓
streaming
↓
periodic resync
```

---

# 19. Frecuencia de resync

No hardcodear todavía.

Debe ser configurable y medirse.

Ejemplo experimental:

```text
cada 1–5 segundos
```

Luego ajustar según:

```text
clock stability
network overhead
drift
```

---

# 20. Quest como autoridad de presentación

El visor debe gobernar el tiempo de presentación.

Razón:

el Quest y su runtime OpenXR conocen mejor el instante esperado por el compositor.

Flujo:

```text
Quest obtains predicted_display_time
↓
Quest sends target timing
↓
PC predicts pose/render for that time
```

---

# 21. Predicted display time

Cada ciclo de frame en Quest debe obtener:

```text
predicted_display_time
```

Este timestamp será crítico para:

```text
pose prediction
render scheduling
frame deadline
reprojection
frame age
```

---

# 22. Render target time

El servidor debe intentar producir un frame para un tiempo específico.

No simplemente:

```text
render now
```

sino:

```text
render for predicted display time T
```

---

# 23. Tracking timestamp

Toda pose debe conservar:

```text
sample_time
```

Ejemplo:

```rust
pub struct TrackedPose {
    pub sample_time: TimestampNs,
    ...
}
```

Nunca reemplazarla por el tiempo de recepción.

---

# 24. Tracking age

Métrica:

```text
tracking_age =
render_target_time - tracking_sample_time
```

Permite saber cuán vieja es la pose usada para producir el frame.

---

# 25. Pose prediction

Entrada:

```text
position
orientation
linear velocity
angular velocity
sample_time
target_time
```

Salida:

```text
predicted pose
```

---

# 26. Prediction horizon

```text
prediction_horizon =
target_time - sample_time
```

Debe registrarse por frame.

---

# 27. Límites de predicción

No extrapolar indefinidamente.

Debe existir:

```text
max_prediction_horizon
```

Si la pose es demasiado vieja:

```text
mark low confidence
```

o:

```text
do not use advanced prediction
```

---

# 28. Frame timing record

Cada frame debería conservar un registro como:

```rust
pub struct FrameTiming {
    pub frame_id: FrameId,

    pub tracking_sample_time: TimestampNs,
    pub predicted_display_time: TimestampNs,

    pub frame_acquired: Option<TimestampNs>,

    pub encode_start: Option<TimestampNs>,
    pub encode_end: Option<TimestampNs>,

    pub packetize_end: Option<TimestampNs>,
    pub network_send: Option<TimestampNs>,

    pub network_receive: Option<TimestampNs>,

    pub decode_start: Option<TimestampNs>,
    pub decode_end: Option<TimestampNs>,

    pub warp_start: Option<TimestampNs>,
    pub warp_end: Option<TimestampNs>,

    pub submit_time: Option<TimestampNs>,
    pub presented_estimate: Option<TimestampNs>,
}
```

---

# 29. Timestamps opcionales

No todos los backends podrán reportar todos los tiempos.

Por eso algunos campos pueden ser:

```text
Option<Timestamp>
```

Nunca inventar valores faltantes.

---

# 30. Frame age

Métrica principal:

```text
frame_age =
current_time - source_frame_time
```

o una variante bien definida según el punto del pipeline.

Se deben documentar varios tipos de age si es necesario:

```text
source age
decode age
presentation age
```

---

# 31. Pipeline latency

Se debe poder calcular:

```text
encode latency
network latency
decode latency
warp latency
queue latency
submission latency
```

---

# 32. Encode latency

```text
encode_latency =
encode_end - encode_start
```

---

# 33. Network latency

Solo puede estimarse correctamente si los relojes están sincronizados.

```text
network_latency =
receive_time_synced - send_time_synced
```

---

# 34. Decode latency

```text
decode_latency =
decode_end - decode_start
```

---

# 35. Warp latency

```text
warp_latency =
warp_end - warp_start
```

---

# 36. Queue latency

Cada cola importante debe permitir medir:

```text
enqueue_time
dequeue_time
```

Entonces:

```text
queue_latency =
dequeue_time - enqueue_time
```

---

# 37. Deadline del frame

Cada frame debe tener:

```text
presentation_deadline
```

Conceptualmente:

```text
deadline =
predicted_display_time - safety_margin
```

---

# 38. Safety margin

El sistema debe reservar tiempo para:

```text
decoder completion
reprojection
OpenXR submit
compositor
```

La cantidad exacta deberá medirse.

---

# 39. Late frame policy

Si:

```text
estimated_completion_time > deadline
```

se debe considerar:

```text
drop
reuse previous frame
reprojection
recovery
```

según el estado del sistema.

---

# 40. No procesar frames condenados

Regla:

> Si un frame ya no tiene posibilidad razonable de llegar a tiempo, no debe consumir recursos críticos innecesariamente.

---

# 41. FrameScheduler

Responsabilidad:

```text
choose next frame
evaluate deadline
estimate completion
drop late work
coordinate presentation
```

---

# 42. Scheduler input

```text
predicted_display_time
current_time
network estimate
decode estimate
warp estimate
queue depth
frame availability
```

---

# 43. Estimated completion time

Ejemplo:

```text
current_time
+
estimated remaining network
+
estimated decode
+
estimated warp
+
submission margin
```

---

# 44. Adaptive deadline model

SnailXR no debería utilizar márgenes fijos para siempre.

En el futuro:

```text
moving average
percentiles
EWMA
```

pueden producir mejores estimaciones.

---

# 45. Percentiles

No medir únicamente promedio.

Registrar:

```text
p50
p90
p95
p99
```

Especialmente para:

```text
RTT
jitter
encode
decode
frame age
```

---

# 46. Jitter temporal

Definir:

```text
variation in packet or frame arrival timing
```

No confundir jitter con RTT.

---

# 47. Frame pacing

Objetivo:

```text
stable presentation intervals
```

Ejemplo para 90 Hz:

```text
~11.11 ms
```

No basta con promedio de 90 FPS.

---

# 48. Frame interval

Registrar:

```text
presented_frame_n_time
presented_frame_n+1_time
```

Entonces:

```text
frame_interval
```

---

# 49. Pacing variance

Debe medirse.

Dos sistemas pueden tener:

```text
90 FPS promedio
```

pero uno ser mucho más estable.

---

# 50. Refresh rates

SnailXR debe soportar diferentes tasas negociadas:

```text
72 Hz
80 Hz
90 Hz
120 Hz
```

según dispositivo y runtime.

---

# 51. Frame duration target

Ejemplos:

```text
72 Hz  ≈ 13.89 ms
80 Hz  = 12.50 ms
90 Hz  ≈ 11.11 ms
120 Hz ≈ 8.33 ms
```

Estos valores son presupuestos completos de frame.

---

# 52. Latency budget

Cada frame puede tener un presupuesto conceptual:

```text
tracking
prediction
render
encode
network
decode
warp
submit
```

El objetivo será medir qué porcentaje consume cada etapa.

---

# 53. No fijar presupuestos prematuramente

No definir todavía:

```text
encode must be 2 ms
network must be 1 ms
```

como obligación rígida.

Primero benchmark.

---

# 54. Motion-to-photon

SnailXR podrá mantener una estimación de:

```text
motion-to-photon latency
```

pero debe marcarse como:

```text
estimated
```

si no existe instrumentación física.

---

# 55. MTP estimate

Conceptualmente:

```text
tracking sample
↓
pose prediction
↓
render
↓
encode
↓
network
↓
decode
↓
warp
↓
display
```

La suma de etapas puede aproximarlo.

---

# 56. Photon-level validation

Futuro laboratorio:

```text
high-speed camera
photodiode
LED/controller event
```

para medir latencia física real.

No requisito del MVP.

---

# 57. SnailTrace integration

Timing debe integrarse profundamente con SnailTrace.

Cada evento crítico:

```text
FrameCaptured
EncodeStart
EncodeEnd
NetworkSend
NetworkReceive
DecodeStart
DecodeEnd
Presented
```

debe tener timestamp monotónico.

---

# 58. Telemetry must not block timing

Los eventos temporales deben registrarse con overhead mínimo.

No hacer en thread realtime:

```text
file I/O
JSON formatting
database writes
UI rendering
```

---

# 59. Trace queue

Flujo:

```text
realtime stage
↓
small event
↓
bounded queue
↓
telemetry worker
```

Si se satura:

```text
drop trace event
```

antes que retrasar el pipeline.

---

# 60. Clock conversion

Debe existir una API única:

```rust
pub trait ClockMapper {
    fn pc_to_quest(&self, t: PcTimestamp) -> QuestTimestamp;
    fn quest_to_pc(&self, t: QuestTimestamp) -> PcTimestamp;
}
```

Evitar conversiones manuales dispersas.

---

# 61. Confidence

Toda sincronización debe poder expresar confianza.

Ejemplo:

```text
HIGH
MEDIUM
LOW
UNSYNCED
```

---

# 62. Unsynced state

Si la sincronización se pierde:

```text
do not fabricate precision
```

El sistema puede seguir funcionando degradadamente, pero debe marcar métricas como no confiables.

---

# 63. Clock recovery

Si el offset cambia abruptamente:

```text
enter resync state
```

No aplicar un salto grande instantáneo si puede romper scheduling.

---

# 64. Smooth correction

En ciertos casos:

```text
gradual correction
```

puede ser mejor que:

```text
instant jump
```

Esto debe validarse experimentalmente.

---

# 65. Pausas y suspensión

Android/Quest puede:

```text
sleep
pause
resume
```

Al reanudar:

```text
clock sync invalidated
```

y debe repetirse.

---

# 66. PC suspend/resume

Después de suspensión:

```text
session timing must resync
```

No confiar en estimaciones anteriores.

---

# 67. Runtime restart

Si cambia o se reinicia:

```text
SteamVR
OpenXR runtime
Monado
```

la capa timing debe revisar sus referencias temporales.

---

# 68. Runtime independence

`pcvr-timing` no debe depender de:

```text
SteamVR
OpenXR
Monado
Android
```

Las capas de integración transforman timestamps nativos hacia tipos de SnailXR.

---

# 69. OpenXR integration

El cliente Quest será responsable de convertir:

```text
OpenXR predicted display time
```

al dominio temporal interno definido por SnailXR.

La conversión exacta debe permanecer aislada en la integración OpenXR.

---

# 70. Runtime adapter timing

Cada runtime de PC debe implementar métodos genéricos para:

```text
frame timing
pose timing
frame acquisition timing
```

sin exponer detalles específicos al core.

---

# 71. Timing test mode

Debe existir un modo sin VR real.

Ejemplo:

```text
MockRuntime
+
simulated display clock
```

para probar:

```text
clock sync
frame scheduling
deadline policy
drift
```

---

# 72. Simulation parameters

Timing lab debe permitir:

```text
artificial RTT
artificial jitter
clock offset
clock drift
encode delay
decode delay
frame stalls
```

---

# 73. timing-lab

Crear:

```text
labs/timing-lab/
```

Objetivos:

```text
validate sync math
simulate clock drift
test scheduler
test deadline drops
generate latency graphs
```

---

# 74. Tests de clock sync

Casos:

```text
zero offset
positive offset
negative offset
constant RTT
variable RTT
outlier RTT
clock drift
packet loss
reordered sync messages
```

---

# 75. Tests de scheduler

Casos:

```text
frame early
frame exactly on time
frame slightly late
frame very late
decode stall
network stall
multiple queued frames
```

---

# 76. Invariantes temporales

```text
monotonic timestamps never move backwards

remote timestamps are never directly compared
without clock mapping

every frame keeps one FrameId

tracking sample time is preserved

predicted display time is explicit

late frames must not accumulate indefinitely

timing telemetry must not block realtime work
```

---

# 77. Thread safety

`ClockSyncState` será leído frecuentemente.

Debe evitar:

```text
large mutex contention
```

Opciones futuras:

```text
atomic snapshot
RwLock
lock-free snapshot
```

Solo optimizar después de medir.

---

# 78. Snapshot model

Buena opción conceptual:

```rust
pub struct TimingSnapshot {
    pub offset_ns: i64,
    pub drift_ppm: f64,
    pub rtt_ns: u64,
    pub confidence: f32,
}
```

Los threads realtime leen una snapshot inmutable.

---

# 79. Moving statistics

Para métricas:

```text
EWMA
rolling median
rolling percentiles
```

No guardar muestras ilimitadamente.

---

# 80. Bounded history

Ejemplo:

```text
last 128 samples
```

o similar.

El tamaño debe ser configurable.

---

# 81. SnailFlow integration

SnailFlow podrá usar:

```text
RTT
jitter
frame age
decode latency
queue latency
missed deadlines
```

para adaptar:

```text
bitrate
resolution
frame rate
packet strategy
```

---

# 82. SnailWarp integration

SnailWarp necesita:

```text
original pose time
latest pose time
predicted display time
```

para calcular corrección temporal.

---

# 83. Warp age

Métrica futura:

```text
warp_pose_age
```

Permite saber cuánto movimiento se corrige después del decode.

---

# 84. SnailScale timing

Todo upscale debe medir:

```text
scale_start
scale_end
```

Si consume demasiado presupuesto:

```text
disable
reduce quality
fallback
```

---

# 85. Timing quality levels

Ejemplo futuro:

```text
TimingQuality::Excellent
TimingQuality::Good
TimingQuality::Degraded
TimingQuality::Unsynced
```

Puede ayudar a debugging y UI.

---

# 86. Dashboard

Mostrar:

```text
RTT
jitter
clock offset
clock drift
tracking age
encode
network
decode
warp
frame age
deadline misses
```

No mostrar solamente:

```text
Latency: 25 ms
```

---

# 87. Deadline miss metric

Registrar:

```text
frames_missed_deadline
```

y:

```text
deadline_miss_rate
```

---

# 88. Drop reasons

Cuando se descarte un frame:

```text
TooLate
MissingPackets
DecoderBacklog
NewerFrameAvailable
RuntimeReset
NetworkRecovery
```

Debe quedar registrado.

---

# 89. Frame lifetime

Estados temporales:

```text
Created
Encoding
InFlight
Received
Decoding
Ready
Submitted
Presented
Dropped
```

Cada transición puede tener timestamp.

---

# 90. Frame timeline

Ejemplo:

```text
Frame 18372

Tracking     ●
Render        ████
Encode            ██
Network             █
Decode               ██
Warp                   █
Wait                    ██
Display                   │
```

SnailTrace debe poder producir una representación equivalente.

---

# 91. Timing API boundaries

Separar:

```text
clock sync
clock mapping
frame timing
statistics
scheduler
```

Evitar un único `TimingManager` gigantesco.

---

# 92. Crate structure

Propuesta:

```text
pcvr-timing/
├── clock.rs
├── sync.rs
├── mapping.rs
├── frame.rs
├── scheduler.rs
├── stats.rs
└── lib.rs
```

---

# 93. clock.rs

Responsable de:

```text
timestamp types
monotonic clock abstractions
duration helpers
```

---

# 94. sync.rs

Responsable de:

```text
clock sync samples
RTT calculation
offset estimation
drift estimation
outlier rejection
```

---

# 95. mapping.rs

Responsable de:

```text
PC ↔ Quest conversion
```

---

# 96. frame.rs

Responsable de:

```text
FrameTiming
stage timestamps
frame age calculations
```

---

# 97. scheduler.rs

Responsable de:

```text
deadline calculation
late frame policy
presentation planning
```

---

# 98. stats.rs

Responsable de:

```text
rolling statistics
percentiles
EWMA
deadline miss rate
```

---

# 99. Errores de timing

Ejemplos:

```text
ClockUnsynchronized
InvalidTimestampOrder
PredictionTooFar
ExpiredFrame
ClockMappingUnavailable
```

---

# 100. Invalid timestamp order

Si:

```text
encode_end < encode_start
```

no ocultar el problema.

Registrar:

```text
TimingInvariantViolation
```

---

# 101. Debug assertions

En desarrollo:

```rust
debug_assert!(encode_end >= encode_start);
```

donde aplique.

No depender únicamente de assertions para inputs de red.

---

# 102. Serialization

Los timestamps enviados por protocolo deben ser:

```text
integer
fixed width
documented domain
```

Evitar floats.

---

# 103. Overflow

Al usar `u64` nanoseconds hay margen enorme, pero todas las restas deben validar orden o usar tipos seguros.

---

# 104. Signed offsets

Clock offset puede ser positivo o negativo.

Usar:

```text
i64
```

para offset.

---

# 105. Duration types

Duraciones no deben ser negativas.

Usar:

```text
u64
```

o un wrapper validado.

---

# 106. Benchmarking

Microbenchmarks para:

```text
timestamp read
clock mapping
scheduler decision
stats update
trace event creation
```

---

# 107. Performance target

No fijar aún números absolutos.

Pero estas operaciones deben ser suficientemente pequeñas para usarse en rutas realtime.

---

# 108. Sampling overhead

SnailTrace debe medir su propio impacto.

Comparar:

```text
tracing OFF
tracing ON
```

---

# 109. Timing versioning

Cambios en semántica temporal que afecten protocolo requieren:

```text
PROTOCOL.md update
TIMING.md update
compatibility review
```

---

# 110. Definition of Done

Una función de timing no está terminada hasta:

```text
tener fórmula documentada
tener clock domain definido
tener tests
manejar outliers
manejar invalid states
exponer métricas
ser benchmarkeada si está en hot path
```

---

# 111. Reglas para Codex

Agregar a `AGENTS.md`:

```markdown
## Timing rules

SnailXR realtime timing must use monotonic clocks.

Never compare PC and Quest timestamps directly.
Always convert through the clock mapping layer.

Preserve the original tracking sample timestamp.

Every frame must retain:
- FrameId
- predicted display time
- stage timing information where available

Do not process frames indefinitely after their presentation
deadline has passed.

Do not use wall-clock time for frame scheduling.

Do not add hidden sleeps to realtime paths.

Timing changes require:
- documentation
- tests
- clock-domain review
- benchmark when used in a hot path
```

---

# 112. MVP de timing

La primera implementación debe incluir:

```text
TimestampNs
DurationNs
ClockSyncRequest/Response math
RTT
offset
outlier rejection básico
ClockMapper
Tracking sample time
Predicted display time
FrameId integration
basic FrameTiming
basic deadline check
```

No implementar todavía:

```text
Kalman filters
complex prediction
custom SpaceWarp timing
advanced drift compensation
physical motion-to-photon measurement
```

---

# 113. Orden de implementación

```text
1. timestamp types
2. monotonic clock wrapper
3. clock sync sample
4. RTT calculation
5. offset calculation
6. sample filtering
7. ClockMapper
8. FrameTiming
9. basic scheduler
10. timing-lab
11. Quest integration
12. continuous resync
13. drift measurement
```

---

# 114. Diagrama temporal general

```text
QUEST                                         PC

Pose sampled
Tq0 ●
    │
    │ Tracking packet
    ├────────────────────────────────────────> ● Tp1
    │                                           │
    │                                           │ Pose prediction
    │                                           │ Render
    │                                           │ Encode
    │                                           ● Tp2
    │                                             \
    │                                              \ Video
    │                                               \
    ● Tq3 <─────────────────────────────────────────┘
    │
    │ Decode
    │
    │ Optional Scale
    │
    │ Optional Warp with latest pose
    │
    ● Submit
    │
    ● Predicted Display Time
```

Todos esos puntos deben poder expresarse en un dominio temporal comparable.

---

# 115. Filosofía final

SnailXR Timing debe favorecer:

```text
monotonic time over wall time
deadlines over queues
fresh poses over old poses
measured latency over guessed latency
explicit clock domains over implicit conversion
percentiles over averages only
simple algorithms before complex predictors
```

La sincronización temporal será una de las piezas fundamentales de SnailXR y deberá permanecer desacoplada de SteamVR, OpenXR, codecs, networking y UI.

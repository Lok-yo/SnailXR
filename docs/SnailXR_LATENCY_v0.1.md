# SnailXR
## LATENCY.md
### Presupuesto, medición y optimización de latencia v0.1

> **Estado:** Borrador técnico inicial  
> **Proyecto:** SnailXR  
> **Objetivo:** Definir cómo SnailXR medirá, clasificará y reducirá la latencia total del sistema sin depender de percepciones subjetivas ni optimizaciones no verificadas.

---

# 1. Objetivo principal

La latencia es una de las métricas centrales de SnailXR.

El objetivo no es solamente conseguir muchos FPS.

SnailXR debe saber:

```text
qué tan vieja es la pose usada
cuánto tarda el render
cuánto tarda el encode
cuánto tarda la red
cuánto tarda el decode
cuánto tiempo espera un frame
cuándo se presenta
```

La optimización deberá basarse en datos medidos.

---

# 2. Principio central

> No optimization without measurement.

Toda mejora debe compararse con una línea base.

Ejemplo:

```text
antes:
frame_age p95 = 24.1 ms

después:
frame_age p95 = 19.8 ms
```

No aceptar como evidencia suficiente:

```text
"se siente más rápido"
```

---

# 3. Tipos de latencia

SnailXR distinguirá varios conceptos.

```text
tracking age
render latency
encode latency
network latency
decode latency
queue latency
warp latency
scale latency
presentation latency
frame age
motion-to-photon estimate
```

No mostrar únicamente:

```text
Latency: 25 ms
```

---

# 4. Tracking age

Definición:

```text
tracking_age =
render_target_time - tracking_sample_time
```

Indica qué tan vieja era la pose utilizada para producir un frame.

---

# 5. Render latency

```text
render_latency =
render_end - render_start
```

Si el runtime no expone ambos tiempos, registrar solamente lo que realmente pueda medirse.

---

# 6. Encode latency

```text
encode_latency =
encode_end - encode_start
```

Debe medirse por frame.

---

# 7. Network latency

Con relojes sincronizados:

```text
network_latency =
receive_time - send_time
```

Debe marcarse como estimada si la sincronización no tiene suficiente confianza.

---

# 8. Decode latency

```text
decode_latency =
decode_end - decode_start
```

Debe distinguir:

```text
submit to decoder
decoder output ready
```

si la API lo permite.

---

# 9. Queue latency

Toda cola crítica debería permitir:

```text
enqueue timestamp
dequeue timestamp
```

Entonces:

```text
queue_latency =
dequeue - enqueue
```

---

# 10. Frame age

Métrica principal de frescura.

Ejemplo conceptual:

```text
frame_age =
presentation_time - source_frame_time
```

Se deben documentar variantes concretas:

```text
source age
receive age
decode age
presentation age
```

---

# 11. Motion-to-photon

SnailXR podrá calcular una estimación de:

```text
motion-to-photon latency
```

Pipeline conceptual:

```text
motion sampled
↓
tracking transmitted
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

Hasta contar con instrumentación física, debe mostrarse como:

```text
Estimated MTP
```

---

# 12. Presupuesto temporal

Cada frecuencia de refresco tiene un presupuesto aproximado.

```text
72 Hz  ≈ 13.89 ms/frame
80 Hz  = 12.50 ms/frame
90 Hz  ≈ 11.11 ms/frame
120 Hz ≈ 8.33 ms/frame
```

Esto no significa que toda la cadena de PCVR deba caber literalmente dentro de un único intervalo sin pipelining, pero sí sirve para comprender la presión temporal del sistema.

---

# 13. Pipeline completo

```text
Tracking
 ↓
Prediction
 ↓
Runtime / Render
 ↓
Capture
 ↓
Encode
 ↓
Packetize
 ↓
Network
 ↓
FrameAssembler
 ↓
Decode
 ↓
Scale
 ↓
Warp
 ↓
OpenXR Submit
 ↓
Display
```

Cada etapa debe ser medible cuando sea posible.

---

# 14. Latency budget

El sistema debe construir un presupuesto dinámico.

Ejemplo:

```text
Tracking age       2.0 ms
Render             5.2 ms
Encode             2.7 ms
Network            1.8 ms
Decode             3.0 ms
Warp               0.9 ms
Queue/Wait          2.1 ms
-------------------------
Estimated total   17.7 ms
```

Los valores son ilustrativos, no objetivos fijos.

---

# 15. No fijar números arbitrarios

No definir reglas como:

```text
network must be < 1 ms
encode must be < 2 ms
```

sin medición real.

Primero:

```text
baseline
```

Después:

```text
target
```

---

# 16. Baseline

Toda etapa nueva debe generar una línea base.

Ejemplo:

```text
hardware:
GPU
CPU
Quest model
router
codec
resolution
refresh rate
bitrate
transport
```

Sin contexto de hardware, una cifra de latencia tiene poco valor.

---

# 17. Benchmark profile

Cada benchmark debe guardar:

```text
hardware
software version
runtime
codec
resolution
refresh rate
bitrate
network conditions
transport
timestamp
commit hash
```

---

# 18. Commit correlation

Todo resultado importante debería relacionarse con:

```text
git commit
```

Así se puede saber qué cambio causó una regresión.

---

# 19. Percentiles

No usar solamente promedio.

Métricas recomendadas:

```text
p50
p90
p95
p99
max
```

Especialmente para:

```text
RTT
jitter
encode
decode
frame age
queue latency
deadline misses
```

---

# 20. Por qué percentiles

Ejemplo:

```text
average = 10 ms
```

puede ocultar:

```text
p99 = 35 ms
```

En VR, los picos son perceptibles.

---

# 21. Jitter

Definir como variación temporal.

Puede aparecer en:

```text
network
frame arrival
decode completion
presentation
```

---

# 22. Frame pacing

No basta con:

```text
90 FPS
```

Debe medirse estabilidad entre frames.

Ejemplo:

```text
11 ms
11 ms
11 ms
30 ms
4 ms
```

Aunque el promedio parezca correcto, la experiencia puede ser mala.

---

# 23. Pacing variance

Registrar:

```text
frame interval variance
p95 frame interval
max frame interval
```

---

# 24. Missed deadlines

Métrica:

```text
deadline_miss_rate
```

Ejemplo:

```text
0.8% frames missed deadline
```

---

# 25. Drop rate

Registrar:

```text
dropped_frames_total
dropped_frames_rate
```

Clasificar por motivo.

---

# 26. Drop reasons

Ejemplos:

```text
TooLate
NewerFrameAvailable
MissingPackets
DecoderBacklog
EncoderBacklog
RuntimeReset
NetworkRecovery
QueueFull
```

---

# 27. Frame deadline

Cada frame tendrá:

```text
target_display_time
```

y un margen.

Conceptualmente:

```text
deadline =
target_display_time - required_finalization_margin
```

---

# 28. Late-frame policy

Si:

```text
estimated_completion_time > deadline
```

opciones:

```text
drop frame
reuse previous frame
warp previous frame
request recovery
```

según contexto.

---

# 29. No acumular frames tarde

Regla obligatoria:

```text
late frames must not build backlog
```

---

# 30. Latest-frame semantics

Cuando sea seguro:

```text
newer frame > old frame
```

Esto aplica especialmente a:

```text
tracking
telemetry snapshots
some video queues
```

---

# 31. Pipeline stages

SnailTrace debe usar nombres estables.

Propuesta:

```text
TrackingSample
TrackingReceive
RenderStart
RenderEnd
Capture
EncodeStart
EncodeEnd
Packetize
NetworkSend
NetworkReceive
FrameAssembled
DecodeStart
DecodeEnd
ScaleStart
ScaleEnd
WarpStart
WarpEnd
Submit
PresentedEstimate
Dropped
```

---

# 32. Trace event schema

Ejemplo:

```rust
pub struct TraceEvent {
    pub frame_id: Option<FrameId>,
    pub stage: TraceStage,
    pub timestamp: TimestampNs,
    pub thread_id: u32,
}
```

---

# 33. Low-overhead tracing

El tracing no debe causar más latencia de la que intenta medir.

Evitar en hot path:

```text
string formatting
disk writes
JSON
allocation per event
```

---

# 34. Binary trace events

Preferir eventos compactos.

Ejemplo:

```text
frame_id
stage_id
timestamp
small metadata
```

---

# 35. Trace buffering

Usar:

```text
bounded ring buffer
```

o equivalente.

Si se llena:

```text
drop trace
```

antes que bloquear VR.

---

# 36. SnailTrace viewer

Herramienta futura:

```text
tools/trace-viewer/
```

Debe visualizar:

```text
frame timeline
network timeline
queue delays
deadline misses
stage histograms
percentiles
```

---

# 37. Frame timeline

Ejemplo:

```text
Frame 18372

Tracking   ●
Render      █████
Encode           ██
Network            █
Decode              ██
Warp                  █
Wait                   ██
Display                  │
```

---

# 38. Histograms

Para cada etapa:

```text
encode histogram
network histogram
decode histogram
frame age histogram
```

---

# 39. Regression detection

Un cambio puede considerarse regresión si:

```text
p95 latency worsens
deadline miss rate rises
queue depth rises
CPU usage rises significantly
```

sin beneficio compensatorio.

---

# 40. Performance budget review

Toda feature importante debe responder:

```text
qué latencia agrega
qué latencia elimina
qué calidad mejora
qué recursos consume
```

---

# 41. SnailScale budget

Medir:

```text
scale latency
GPU cost
power cost
visual quality
```

Si agrega demasiado tiempo:

```text
fallback
```

---

# 42. SnailWarp budget

Medir:

```text
warp latency
pose freshness
visual correction
artifact rate
```

---

# 43. SnailFlow budget

Adaptación no debe oscilar.

Medir:

```text
reaction time
stability
quality changes
latency changes
```

---

# 44. Codec comparison

Comparar:

```text
H.264
HEVC
AV1
```

por:

```text
encode latency
decode latency
quality
bitrate
hardware support
power usage
recovery behavior
```

---

# 45. Encoder preset benchmarking

Cada backend debe probar diferentes presets.

Ejemplo:

```text
low latency
ultra low latency
quality
balanced
```

No asumir que el preset con mejor calidad es adecuado para VR.

---

# 46. GPU copy latency

Medir:

```text
render target
↓
copy
↓
encoder input
```

Objetivo futuro:

```text
zero-copy
```

---

# 47. CPU copy latency

Registrar copias grandes.

Ejemplo:

```text
GPU → CPU
CPU → encoder
```

Pueden convertirse en grandes fuentes de latencia.

---

# 48. Network latency decomposition

Cuando sea posible distinguir:

```text
sender queue
kernel
Wi-Fi
receiver kernel
receiver queue
```

No todo podrá medirse directamente.

---

# 49. Socket queue latency

Si se puede observar:

```text
send enqueue time
actual send completion estimate
```

registrarlo.

---

# 50. Decode queue

Hardware decoders pueden ocultar buffering interno.

Debe detectarse mediante:

```text
input submit timestamp
output ready timestamp
```

---

# 51. Hidden buffering

Uno de los objetivos de SnailXR será detectar buffers invisibles.

Ejemplos:

```text
encoder buffering
driver buffering
socket buffering
decoder buffering
runtime buffering
```

---

# 52. Buffer detection

Se puede inferir por:

```text
increasing frame age
stable throughput
stable FPS
```

Si los frames salen cada vez más viejos, puede existir backlog.

---

# 53. Frame age > FPS

Regla conceptual:

> Un sistema con FPS altos pero frame age elevado no es realmente de baja latencia.

---

# 54. Latency vs quality

Toda optimización visual debe considerar trade-off.

Ejemplo:

```text
+10% image quality
+4 ms latency
```

puede no ser aceptable.

---

# 55. Latency vs bandwidth

Ejemplo:

```text
lower bitrate
→ lower congestion
→ potentially lower latency
→ lower quality
```

SnailFlow manejará este equilibrio.

---

# 56. Latency vs FEC

FEC puede:

```text
reduce loss impact
```

pero:

```text
increase bandwidth
increase compute
increase packet delay
```

Debe medirse.

---

# 57. Latency vs retransmission

Retransmisión solo tiene sentido si:

```text
recovery completes before deadline
```

---

# 58. Latency vs batching

Batching puede reducir overhead.

Pero:

```text
waiting to form batch
```

puede aumentar latencia.

---

# 59. Latency vs thread count

Más threads no significa menor latencia.

Puede aumentar:

```text
context switches
synchronization
cache misses
```

---

# 60. Thread affinity

Futuro experimento:

```text
CPU pinning
priority
affinity
```

Solo después de benchmark.

---

# 61. Realtime priorities

Posible estudiar:

```text
platform thread priority APIs
```

con mucho cuidado.

No requisito MVP.

---

# 62. Linux experiments

Investigar:

```text
scheduler behavior
CPU affinity
network stack
```

pero evitar optimizaciones exclusivas si rompen portabilidad del core.

---

# 63. Windows experiments

Medir:

```text
thread priorities
timer behavior
driver overhead
```

---

# 64. Quest thermal behavior

La latencia puede cambiar por:

```text
thermal throttling
power limits
decoder load
warp load
scale load
```

Debe medirse durante sesiones largas.

---

# 65. Soak latency tests

Ejemplo:

```text
15 min
1 h
2 h
8 h
```

Comparar:

```text
latency start
latency end
temperature
clock drift
queue growth
```

---

# 66. Thermal regressions

Una feature puede parecer buena durante 2 minutos y empeorar después.

Por eso:

```text
short benchmark != complete benchmark
```

---

# 67. Warm-up period

Benchmarks deben considerar:

```text
encoder warmup
decoder warmup
JIT if any
clock sync stabilization
network stabilization
```

---

# 68. Benchmark phases

Ejemplo:

```text
warmup
measurement
cooldown
```

---

# 69. Repeatability

Ejecutar múltiples veces.

No confiar en una sola corrida.

---

# 70. Environment notes

Registrar:

```text
router
distance
Wi-Fi band
channel
other network traffic
Quest battery
temperature
PC load
```

---

# 71. Baseline network test

Primero medir:

```text
Ethernet / LAN baseline
```

después:

```text
Wi-Fi
```

Esto ayuda a separar problemas de pipeline vs red.

---

# 72. Synthetic frame benchmark

Antes de SteamVR:

```text
synthetic frame generator
```

permite medir:

```text
encode
network
decode
presentation
```

sin ruido del runtime.

---

# 73. Mock runtime benchmark

Usar:

```text
MockRuntime
```

para comparar cambios de arquitectura.

---

# 74. SteamVR benchmark

SteamVR será un backend más.

Medir:

```text
runtime overhead
frame acquisition overhead
pose submit overhead
```

---

# 75. OpenXR runtime benchmark

Comparar luego:

```text
SteamVR
OpenXR runtime
Monado
```

sin cambiar el resto del pipeline.

---

# 76. Runtime independence

LATENCY.md no debe asumir que SteamVR está siempre presente.

Las métricas deben ser genéricas:

```text
runtime frame acquisition
runtime pose submission
runtime wait
```

---

# 77. End-to-end test

Debe existir un benchmark:

```text
Quest tracking
→ PC
→ frame
→ Quest
→ present
```

---

# 78. Physical end-to-end measurement

Futuro:

```text
high-speed camera
LED trigger
photodiode
controller event
```

Para validar:

```text
Estimated MTP
```

contra:

```text
Measured MTP
```

---

# 79. Visual latency test pattern

Crear escena con:

```text
high contrast flash
frame counter
moving bar
timestamp
```

Útil para cámara lenta.

---

# 80. Frame counter overlay

El frame sintético debe incluir:

```text
FrameId
server timestamp
```

para debugging visual.

---

# 81. Latency classes

Futuro:

```text
Excellent
Good
Acceptable
Degraded
Critical
```

No definir umbrales comerciales todavía.

---

# 82. User-facing latency

UI futura debe evitar mostrar cifras falsas de precisión.

Ejemplo:

```text
Network 2.1 ms
Decode 3.4 ms
Estimated frame age 17.8 ms
```

mejor que:

```text
Latency 17.812346 ms
```

---

# 83. Confidence indicators

Para métricas estimadas:

```text
high confidence
medium confidence
low confidence
```

---

# 84. Unsynchronized state

Si clock sync falla:

```text
network one-way latency unavailable
```

No inventarla usando RTT/2 sin indicarlo.

---

# 85. RTT/2

Puede usarse como aproximación explícita:

```text
estimated one-way ~= RTT / 2
```

solo cuando sea necesario y marcado como estimado.

---

# 86. Logging policy

No inundar logs con cada frame en producción.

Usar:

```text
trace mode
sampling
aggregation
```

---

# 87. Trace sampling

Opcional:

```text
1 of N frames
```

cuando la instrumentación completa no sea necesaria.

---

# 88. Performance counters

Mantener contadores baratos:

```text
frames captured
frames encoded
frames sent
frames decoded
frames presented
frames dropped
```

---

# 89. Queue depth counters

Por etapa:

```text
encoder queue
network queue
decoder queue
presentation queue
```

---

# 90. Alert thresholds

Durante desarrollo:

```text
queue depth > expected
frame age rising
deadline misses rising
```

pueden generar warning.

---

# 91. Automatic regression tests

Futuro CI con benchmarks controlados:

```text
protocol microbench
timing microbench
packet parser
queue operations
trace overhead
```

Hardware VR completo requerirá bench manual o dedicado.

---

# 92. Benchmark storage

Guardar resultados en:

```text
benchmarks/
```

o sistema externo.

Formato:

```text
JSON/CSV
```

para análisis.

---

# 93. Benchmark naming

Ejemplo:

```text
2026-09-04_quest3_av1_90hz_udp.json
```

---

# 94. Visualization

Crear gráficos de:

```text
latency over time
frame age
RTT
jitter
queue depth
deadline misses
```

---

# 95. Correlation analysis

Investigar correlaciones:

```text
RTT ↑
frame age ↑

GPU load ↑
encode latency ↑

temperature ↑
decode latency ↑
```

---

# 96. Root-cause workflow

Cuando haya una regresión:

```text
identify metric
↓
identify stage
↓
compare baseline
↓
reproduce
↓
change one variable
↓
benchmark
```

---

# 97. No shotgun optimization

Evitar cambiar simultáneamente:

```text
codec
transport
threading
buffer size
resolution
```

porque impide saber qué ayudó.

---

# 98. One-variable experiments

Preferir:

```text
same setup
one changed variable
```

---

# 99. Optimization log

Crear:

```text
docs/performance/
```

Ejemplo:

```text
2026-09-zero-copy.md
2026-09-udp-pacing.md
2026-10-decoder-buffering.md
```

---

# 100. ADR para optimizaciones estructurales

Si una optimización cambia arquitectura:

```text
ADR required
```

Ejemplo:

```text
dedicated network thread
lock-free queue
custom allocator
```

---

# 101. SnailFlow metrics input

SnailFlow podrá usar:

```text
frame age
RTT
jitter
loss
encode p95
decode p95
deadline miss rate
queue depth
```

---

# 102. Adaptation objective

SnailFlow debe optimizar:

```text
latency stability
```

no únicamente:

```text
maximum image quality
```

---

# 103. SnailWarp objective

Debe mejorar:

```text
motion freshness
```

sin agregar más costo que beneficio.

---

# 104. SnailScale objective

Debe mejorar:

```text
perceived image quality per transmitted bit
```

con latencia acotada.

---

# 105. Performance feature gates

Funciones experimentales deben poder activarse:

```text
on/off
```

para benchmark A/B.

---

# 106. A/B testing

Ejemplo:

```text
SnailWarp OFF
vs
SnailWarp ON
```

Mismas condiciones.

Comparar:

```text
frame age
visual artifacts
GPU cost
deadline misses
```

---

# 107. Performance invariants

```text
no unbounded realtime queues

every frame keeps FrameId

late frames do not accumulate

telemetry never blocks hot path

clock domains are explicit

percentiles are used for latency evaluation

optimizations require before/after results
```

---

# 108. Crate responsibilities

`pcvr-timing`:

```text
timestamps
deadlines
clock sync
frame timing
```

`pcvr-telemetry`:

```text
metrics
trace events
aggregation
```

`pcvr-transport`:

```text
network metrics
```

`pcvr-media`:

```text
encode/decode stage timing hooks
```

---

# 109. Latency-lab

Crear:

```text
labs/latency-lab/
```

Debe permitir:

```text
synthetic frame source
artificial stage delays
queue simulation
deadline simulation
trace export
```

---

# 110. Artificial delay injection

Permitir:

```text
+1 ms encode
+5 ms network
+3 ms decode
```

para validar que SnailTrace detecte correctamente la fuente.

---

# 111. Artificial stall

Simular:

```text
one 30 ms encode stall
```

y verificar:

```text
frame drop
queue behavior
recovery
```

---

# 112. MVP latency metrics

Primera versión:

```text
RTT
jitter
tracking age
encode latency
network estimate
decode latency
frame age
queue depth
dropped frames
deadline misses
```

---

# 113. No implementar todavía

Posponer:

```text
physical MTP lab
advanced causal analysis
ML latency prediction
complex scheduler prediction
automatic hardware tuning
```

---

# 114. Orden de implementación

```text
1. TraceStage enum
2. FrameTiming hooks
3. encode timing
4. network timing
5. decode timing
6. frame age
7. queue depth
8. drop reasons
9. latency-lab
10. percentiles
11. deadline metrics
12. dashboard
13. regression comparisons
```

---

# 115. Definition of Done

Una optimización de rendimiento no está terminada hasta incluir:

```text
baseline
changed implementation
same test conditions
before/after metrics
percentiles
resource usage
regression check
documentation
```

---

# 116. Reglas para Codex

Agregar a `AGENTS.md`:

```markdown
## Latency and performance rules

No optimization without measurement.

Do not claim a latency improvement without a reproducible
before/after benchmark.

Do not use average latency as the only metric.
Prefer p50/p90/p95/p99 where applicable.

Do not introduce unbounded realtime queues.

Do not keep processing a video frame after it has no
reasonable chance of meeting its presentation deadline.

Every frame must retain its FrameId through the pipeline.

Performance experiments should change one major variable
at a time whenever possible.

Experimental features must support A/B disabling when
practical.

A hot-path optimization requires:
- benchmark
- regression check
- documentation
- architecture review if structural
```

---

# 117. Dashboard conceptual

```text
SnailXR Performance

Refresh          90 Hz
Presented        89.9 FPS

Tracking age      2.1 ms
Render            5.4 ms
Encode             2.8 ms
Network            1.9 ms
Decode             3.2 ms
Warp               0.7 ms

Frame age p50     16.8 ms
Frame age p95     20.7 ms
Frame age p99     25.3 ms

RTT p50            3.8 ms
Jitter p95         0.9 ms
Packet loss        0.12 %

Deadline misses    0.4 %
Dropped frames     0.6 %
```

Los valores son ilustrativos.

---

# 118. Flujo de optimización

```text
Observe
  ↓
Measure
  ↓
Identify bottleneck
  ↓
Form hypothesis
  ↓
Implement experiment
  ↓
Benchmark
  ↓
Compare
  ↓
Keep / Revert
```

---

# 119. Filosofía final

SnailXR debe favorecer:

```text
fresh frames over complete backlog
stable latency over impressive averages
percentiles over averages only
measurements over intuition
simple pipelines over unnecessary complexity
A/B tests over assumptions
reproducible benchmarks over anecdotes
```

La latencia debe tratarse como una propiedad completa del sistema y no como un único número producido por la red.

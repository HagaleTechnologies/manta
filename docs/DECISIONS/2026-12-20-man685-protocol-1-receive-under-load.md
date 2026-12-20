# MAN-685: Protocol-1 reception under host load

## Decision

One worker owns each protocol-1 radio generation's UDP reception, Metis
validation, sequence tracking, IQ demultiplexing, and periodic C&C traffic.
Decoder and recorder reads consume bounded per-DDC queues. The receive worker
publishes each decoded batch under a short queue lock and wakes readers. This
keeps a scheduled decoder or recorder from holding the socket idle. The
existing per-DDC eviction frontier and wire-sequence loss marks retain their
absolute sample positions, so a known hole reaches the recorder as a gap at
the first retained sample after it. Retirement cancels and joins the worker
before the generation's final stop traffic or any replacement control traffic.
A sibling receiver drop only detaches that receiver's queue.

The worker uses normal scheduling priority. It requests a 4 MiB UDP receive
buffer, reads the granted size back once per generation, and logs both values
at debug level. The reported size includes the kernel's accounting overhead;
it is not an IQ payload capacity guarantee. A capped grant is diagnostic,
not an open failure. Host scheduling or sysctl changes are optional operator
tuning, not prerequisites.

The falling-behind advisory is per input and independent of connection
health. It compares the oldest retained packet's host arrival time to the
current monotonic time, using kernel ingress timestamps on supported systems
and socket-read time as fallback. A lag strictly over one second counts.
An over-threshold packet drained or evicted between one-second status polls
keeps the advisory visible for two seconds. No pending IQ and no observation
mean no lag claim. Retirement clears the current generation's observation;
cumulative loss counters remain additive across reconnects. The status JSON
keeps schema 1 and adds optional `falling_behind`; the metric is
`manta_input_falling_behind{source="..."}`. Lag entry logs the source and
the cumulative count of proven lost samples. Subsequent loss increases use
the existing rate-limited warning and are eventually logged even if the
increase arrived during cooldown.

## Verification and limits

The loopback tests exercise eight 96 kS/s receivers, parked readers,
positioned wire gaps, recording sidecars and per-band counters. They prove
mechanics, not the one-hour throughput target on a Red Pitaya. The named
**Red Pitaya busy-hour test** in the MAN-685 plan remains the hardware gate:
run the same eight-receiver 122-16 firmware setup through a quiet hour and a
loaded hour with a lowest-priority CPU-heavy job. Start before the first
measured boundary and continue through the second. Record OS, workload and
wrapper times, actual scheduling class, requested and granted socket buffer,
per-thread CPU time, one-second status and loss scrapes, and every sidecar.
Also run a short old-versus-new worker comparison under the same workload.

For each closed band, divide payload bytes by 8 for cf32 or 4 for ci16.
All eight must hold at least 345,504,000 *stored* complex samples, equivalent
to 3,599 seconds at 96 kS/s. Compare sidecar missing-sample totals with the
loss-counter change over the same capture interval, separating startup,
cutoff and reconnects. Missing samples never add to file length. Separately
capture status, metrics and the log across a controlled lag episode and
recovery. No radio is attached to the cloud test container, so the hardware
result must be recorded after that field run.

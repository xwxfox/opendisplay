# osu! input and presentation stress test

Use the editor's Test mode in a signed-out, offline Wine instance. It allows play
through misses and disables score submission. Enable the map storyboard and
leave background dim low enough for it to be visible.

- Short run: [Death Stream Compilation 3](https://osu.ppy.sh/beatmapsets/193851#osu/460501).
- Endurance run: [The Eternal Reign of Zargothrax](https://osu.ppy.sh/beatmapsets/1275789#osu/2650733).

Generate the trace from the selected difficulty's .osu file:

```sh
python3 research/linux/osu-stress/make-trace.py map.osu input-replay.csv
```

The trace interpolates aim between object heads at 250 Hz by default and sends
alternating Z/X presses. Use `--aim-interval-ms 1` for a 1 kHz sender load.
Slider heads and spinner centers are aim targets. The trace approximates the
input workload and does not model slider geometry or spinner motion.

Copy `input-replay.csv` into the debug iPad app's Documents folder. Launch the
debug build with the following arguments and substitute the actual playfield
rectangle in OpenDisplay's normalized stream coordinates. Measure it with the
game on the virtual output, including any Wine or osu! letterboxing.

```text
-debugInputReplay YES -debugInputReplayPlayfield <x,y,width,height> -debugInputReplayDelay 10
```

The app logs when it has a connection with hardware-input support and starts
the countdown. Start the map's test play so audio time zero aligns with the
end of the countdown. For performance testing record the common active span
even if the starts differ slightly. This is a manually aligned workload,
so hit-window accuracy cannot be inferred. Add `-debugInputReplayPencil YES`
to send aim through the virtual pen's hover path after verifying Wine responds
to the pen. The default uses the normal absolute hardware pointer. Keep
the game focused and the iPad app active throughout the run.

Capture sender and iPad timing logs, including frame sequence gaps,
presentation misses, input injection latency, and replay events skipped for
lateness. Use Auto in editor Test mode for a Linux-only render/capture reference.
Run the trace with gameplay accepting input for the full Wi-Fi pass.

"""Writes voiceA.wav / voiceB.wav (12 s, 48 kHz mono): speech-like sound that
takes turns, with a little overlap and room noise, for the lab's microphones."""

import math
import random
import struct
import sys
import wave

RATE = 48_000
# (start, end) of each person's sentences in the 12 s loop.
TURNS = {"A": [(0.5, 3.2), (6.0, 8.6)], "B": [(3.0, 5.6), (9.0, 11.2)]}
PITCH = {"A": 120.0, "B": 210.0}

random.seed(1)
for name, turns in TURNS.items():
    phase, out = 0.0, []
    for i in range(RATE * 12):
        t = i / RATE
        phase += 2 * math.pi * PITCH[name] * (1 + 0.1 * math.sin(4.4 * t)) / RATE
        s = random.gauss(0, 0.0015)
        if any(a <= t < b for a, b in turns):
            syllable = max(0.0, math.sin(2 * math.pi * 3.5 * t)) ** 0.5
            s += 0.12 * syllable * sum(math.sin(k * phase) / k for k in range(1, 18))
        out.append(int(32767 * max(-1.0, min(1.0, s))))
    with wave.open(f"{sys.argv[1]}/voice{name}.wav", "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(RATE)
        w.writeframes(struct.pack(f"<{len(out)}h", *out))

import math, struct, sys, os
out = sys.argv[1]
SR = 48000

def wav(path, samples):
    data = b''.join(struct.pack('<h', max(-32767, min(32767, int(s * 32767)))) for s in samples)
    hdr = b'RIFF' + struct.pack('<I', 36 + len(data)) + b'WAVE'
    hdr += b'fmt ' + struct.pack('<IHHIIHH', 16, 1, 1, SR, SR * 2, 2, 16)
    hdr += b'data' + struct.pack('<I', len(data))
    open(path, 'wb').write(hdr + data)

def note(freq, dur, amp, decay):
    n = int(SR * dur)
    res = []
    for i in range(n):
        t = i / SR
        attack = min(1.0, t / 0.005)
        env = attack * math.exp(-t * decay)
        # fondamentale + un po' di seconda armonica: timbro morbido tipo campanella
        s = math.sin(2 * math.pi * freq * t) + 0.25 * math.sin(2 * math.pi * 2 * freq * t)
        res.append(amp * env * s / 1.25)
    # coda a zero per evitare click
    fade = int(SR * 0.01)
    for i in range(fade):
        res[n - fade + i] *= 1 - i / fade
    return res

def mix(total, parts):
    buf = [0.0] * int(SR * total)
    for start, samples in parts:
        o = int(SR * start)
        for i, s in enumerate(samples):
            if o + i < len(buf):
                buf[o + i] += s
    return buf

# Salvata: due note ascendenti (La5 -> Mi6), luminose e brevi.
saved = mix(0.32, [(0.0, note(880.0, 0.14, 0.45, 18)), (0.09, note(1318.5, 0.23, 0.5, 14))])
# Errore: due note discendenti piu' gravi (Mi5 -> Si4).
error = mix(0.36, [(0.0, note(659.3, 0.16, 0.5, 14)), (0.13, note(493.9, 0.23, 0.5, 11))])
wav(os.path.join(out, 'saved.wav'), saved)
wav(os.path.join(out, 'error.wav'), error)

# Le icone (app.ico, tray-*.ico) le genera gen_icons.py.

import array
import ctypes as C
import ctypes.util
import math
from pathlib import Path

out = Path(__file__).parent
rate = 44100
frames = 7 * rate + 93
pcm = array.array('h')
rng = 43
for n in range(frames):
    t = n / rate
    beat = t * 2.4
    phase_in_beat = beat % 1
    envelope = math.exp(-2 * phase_in_beat)
    freq = [130.81, 110, 98, 146.83][int(beat / 2) % 4]
    phase = math.tau * freq * t
    dynamics = [0.7, 0.23, 0.0, 0.86][int(beat / 4) % 4]
    rng = (rng * 1664525 + 1013904223) & 0xFFFFFFFF
    transient = (C.c_int32(rng).value / 2147483647) * math.exp(-35 * phase_in_beat)
    for pan in [0.2, -0.5]:
        chord = 0.3 * math.sin(phase) + 0.14 * math.sin(1.5 * phase + pan) + 0.10 * math.sin(2 * phase + pan)
        pcm.append(round(32767 * dynamics * (envelope * chord + 0.26 * transient)))
data = (C.c_short * len(pcm)).from_buffer(pcm)

snd = C.CDLL(ctypes.util.find_library('sndfile'))
class Info(C.Structure):
    _fields_ = [('frames', C.c_int64), ('samplerate', C.c_int), ('channels', C.c_int),
                ('format', C.c_int), ('sections', C.c_int), ('seekable', C.c_int)]
snd.sf_open.argtypes = [C.c_char_p, C.c_int, C.POINTER(Info)]
snd.sf_open.restype = C.c_void_p
snd.sf_writef_short.argtypes = [C.c_void_p, C.POINTER(C.c_short), C.c_int64]
snd.sf_writef_short.restype = C.c_int64
snd.sf_close.argtypes = [C.c_void_p]
ogg = snd.sf_open(bytes(out / 'music.ogg'), 0x20, C.byref(Info(0, rate, 2, 0x200060, 0, 0)))
assert ogg and snd.sf_writef_short(ogg, data, frames) == frames and snd.sf_close(ogg) == 0

lame = C.CDLL(ctypes.util.find_library('mp3lame'))
lame.lame_init.restype = C.c_void_p
for key in ['in_samplerate', 'out_samplerate', 'num_channels', 'brate', 'mode', 'quality']:
    getattr(lame, 'lame_set_' + key).argtypes = [C.c_void_p, C.c_int]
lame.lame_init_params.argtypes = [C.c_void_p]
lame.lame_encode_buffer_interleaved.argtypes = [C.c_void_p, C.POINTER(C.c_short), C.c_int, C.c_void_p, C.c_int]
lame.lame_encode_flush.argtypes = [C.c_void_p, C.c_void_p, C.c_int]
lame.lame_get_lametag_frame.argtypes = [C.c_void_p, C.c_void_p, C.c_size_t]
lame.lame_get_lametag_frame.restype = C.c_size_t
lame.lame_close.argtypes = [C.c_void_p]
for bitrate in [48, 96, 192]:
    enc = lame.lame_init()
    for key, value in [('in_samplerate', rate), ('out_samplerate', rate), ('num_channels', 2),
                       ('brate', bitrate), ('mode', 1), ('quality', 2)]:
        assert getattr(lame, 'lame_set_' + key)(enc, value) == 0
    assert lame.lame_init_params(enc) == 0
    buf = C.create_string_buffer(5 * frames // 4 + 7200)
    n = lame.lame_encode_buffer_interleaved(enc, data, frames, buf, len(buf))
    assert n >= 0
    f = lame.lame_encode_flush(enc, C.byref(buf, n), len(buf) - n)
    assert f >= 0
    tag = C.create_string_buffer(2880)
    count = lame.lame_get_lametag_frame(enc, tag, len(tag))
    assert count < len(tag)
    (out / f'music-{bitrate}.mp3').write_bytes(tag.raw[:count] + buf.raw[count:n+f])
    lame.lame_close(enc)

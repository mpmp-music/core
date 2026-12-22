import math
import struct
from pathlib import Path

def pack(fmt, *data):
    return struct.pack('>' + fmt, *data)

def atom(kind, body):
    return pack('I4s', len(body) + 8, kind) + body

def full(kind, body, flags=0):
    return atom(kind, pack('I', flags) + body)

rate = 8000
frame_length = 1024
pcm = []
rng = 43
for n in range(rate * 3 + 93):
    t = n / rate
    beat = t * 2.4
    freq = [130.81, 110.0, 98.0, 146.83][int(beat / 2) % 4]
    phase = math.tau * freq * t
    chord = 0.3 * math.sin(phase) + 0.14 * math.sin(1.5 * phase + 0.2) + 0.1 * math.sin(2 * phase + 0.2)
    rng = (rng * 1664525 + 1013904223) & 0xFFFFFFFF
    signed = rng if rng < 2**31 else rng - 2**32
    transient = signed / (2**31 - 1) * math.exp(-35 * (beat % 1))
    dynamics = [0.7, 0.23, 0.0, 0.86][int(beat / 4) % 4]
    pcm.append(round(32767 * dynamics * (math.exp(-2 * (beat % 1)) * chord + 0.26 * transient)))
packets = []
for start in range(0, len(pcm), frame_length):
    partial = len(pcm[start:start + frame_length])
    bits = '0' * 19 + ('0' if partial == frame_length else '1') + '001'
    if partial != frame_length:
        bits += f'{partial:032b}'
    bits += ''.join(f'{sample & 0xffff:016b}' for sample in pcm[start:start + frame_length])
    bits += '111'
    bits += '0' * (-len(bits) % 8)
    packets.append(int(bits, 2).to_bytes(len(bits) // 8, 'big'))
count = len(packets)
ftyp = atom(b'ftyp', b'M4A ' + pack('I', 0x200) + b'M4A isomiso2')
mdat = atom(b'mdat', b''.join(packets))
cookie = pack('I6BHIII', frame_length, 0, 16, 40, 10, 14, 1, 255, max(map(len, packets)), rate * 16, rate)
entry = atom(b'alac', bytes(6) + pack('H8xHH4xI', 1, 1, 16, rate << 16) + full(b'alac', cookie))
stsd = full(b'stsd', pack('I', 1) + entry)
stts = full(b'stts', pack('5I', 2, count - 1, frame_length, 1, len(pcm) % frame_length))
stsc = full(b'stsc', pack('4I', 1, 1, count, 1))
stsz = full(b'stsz', pack('II' + 'I'*count, 0, count, *map(len, packets)))
stco = full(b'stco', pack('II', 1, len(ftyp) + 8))
stbl = atom(b'stbl', stsd + stts + stsc + stsz + stco)
dinf = atom(b'dinf', full(b'dref', pack('I', 1) + full(b'url ', b'', 1)))
minf = atom(b'minf', full(b'smhd', bytes(4)) + dinf + stbl)
mdhd = full(b'mdhd', pack('4IHH', 0, 0, rate, len(pcm), 0x55c4, 0))
hdlr = full(b'hdlr', pack('I4s12x', 0, b'soun') + b'SoundHandler\0')
mdia = atom(b'mdia', mdhd + hdlr + minf)
matrix = pack('9I', 65536, 0, 0, 0, 65536, 0, 0, 0, 0x40000000)
tkhd = full(b'tkhd', pack('5I8xhhhh', 0, 0, 1, 0, len(pcm), 0, 0, 256, 0) + matrix + bytes(8), 3)
mvhd = full(b'mvhd', pack('5Ih10x', 0, 0, rate, len(pcm), 65536, 256) + matrix + bytes(24) + pack('I', 2))
moov = atom(b'moov', mvhd + atom(b'trak', tkhd + mdia))
Path(__file__).with_name('music-alac.m4a').write_bytes(ftyp + mdat + moov)

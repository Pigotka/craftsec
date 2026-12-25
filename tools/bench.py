# Compares craftsec builds: python bench.py ROUNDS SECONDS SCENE[,SCENE...] EXE [EXE...]
# Builds take turns, so changing clocks and other programs affect all of them.
# WIRE=300 sends everything through a simulated 300 Mbit/s cable; it needs
# wire.exe beside this file: rustc -O --edition 2021 wire.rs
# All times are in ms, medians; hcpu and ccpu are % of one processor core.
import ctypes, os, re, subprocess, sys, tempfile, time
from collections import defaultdict
here = os.path.dirname(os.path.abspath(__file__))
SCENES = {
    'qhd60':  ['2560x1440@60', '60', '80', []],
    'wide60': ['5120x1440@60', '60', '150', []],
    'fhd120': ['1920x1080@120', '120', '80', []],
    'text60': ['2560x1440@60', '60', '80', ['--text']],
    'wide120': ['5120x1440@120', '120', '150', []],
}
def cpu(p):
    t = [ctypes.c_ulonglong() for _ in range(4)]
    ctypes.windll.kernel32.GetProcessTimes(int(p._handle), *[ctypes.byref(x) for x in t])
    return (t[2].value + t[3].value) / 1e7
def med(v):
    v = sorted(v); return v[len(v) // 2] if v else float('nan')
def run(exe, scene, secs, port):
    size, fps, mbps, extra = SCENES[scene]
    pipes = dict(stdout=subprocess.PIPE, stderr=subprocess.STDOUT, universal_newlines=True)
    at = '127.0.0.1:%d' % port
    h = subprocess.Popen([os.path.abspath(exe), 'host', '--key', key, '--bind', at, '--test', size, '--dry-input', '--stats'] + extra, **pipes)
    time.sleep(0.4)
    wire = os.environ.get('WIRE'); to = at; w = None
    if wire:
        to = '127.0.0.1:%d' % (port + 100)
        w = subprocess.Popen([os.path.join(here, 'wire.exe'), str(port + 100), str(port), wire, str(secs + 2)]); time.sleep(0.2)
    c = subprocess.Popen([os.path.abspath(exe), 'connect', to, '--key', key, '--no-input', '--no-sound', '--background', '--windowed', '1280x360', '--mbps', mbps,
        '--fps', fps, '--seconds', str(secs), '--stats'], **pipes)
    co = c.communicate()[0]; cc = cpu(c); hc = cpu(h); h.kill(); ho = h.communicate()[0]
    if w: w.kill(); w.wait()
    r = defaultdict(list)
    for l in co.splitlines():
        m = re.search(r'client: +([\d.]+) fps +([\d.]+) of.*arrival ([\d.]+)/([\d.]+) ms +capture-to-present ([\d.]+)/([\d.]+)', l)
        if m:
            for k, v in zip(['fps', 'mbps', 'arrive', 'arrive99', 'total', 'total99'], m.groups()): r[k].append(float(v))
    for l in ho.splitlines():
        m = re.search(r'encode ([\d.]+) ms +send ([\d.]+) ms +resent (\d+)', l)
        if m: r['encode'].append(float(m.group(1))); r['send'].append(float(m.group(2))); r['resent'] = [0, 0, float(m.group(3))]
    out = dict((k, med(v[2:])) for k, v in r.items())
    out['hcpu'] = hc / secs * 100; out['ccpu'] = cc / secs * 100
    if not r['total']: print(co, ho)
    return out
if __name__ == '__main__':
    rounds, secs, scenes, exes = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3].split(','), sys.argv[4:]
    key = os.path.join(tempfile.mkdtemp(), 'bench.key')
    with open(key, 'w') as f: f.write('5a' * 32)
    cols = ['total', 'total99', 'arrive', 'encode', 'send', 'fps', 'mbps', 'resent', 'hcpu', 'ccpu']
    print('%-8s %-14s' % ('scene', 'build') + ''.join('%9s' % c for c in cols) + '   totals of each round')
    for s in scenes:
        res = defaultdict(list)
        for i in range(rounds):
            for j, e in enumerate(exes if i % 2 == 0 else exes[::-1]):
                res[e].append(run(e, s, secs, 47840 + (i * 7 + j) % 50))
        for e in exes:
            g = lambda c: med([x.get(c, float('nan')) for x in res[e]])
            print('%-8s %-14s' % (s, e) + ''.join('%9.2f' % g(c) for c in cols) + '   ' + ' '.join('%.2f' % x.get('total', float('nan')) for x in res[e]))
            sys.stdout.flush()

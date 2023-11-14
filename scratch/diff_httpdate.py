import glob, os, difflib

base = os.path.expanduser('~/.cargo/registry/src')
roots = glob.glob(base + '/*/')


def read(v):
    for r in roots:
        d = os.path.join(r, 'httpdate-' + v, 'src')
        if os.path.isdir(d):
            files = {}
            for f in sorted(os.listdir(d)):
                p = os.path.join(d, f)
                if os.path.isfile(p):
                    files[f] = open(p, encoding='utf-8', errors='replace').read().splitlines()
            return files
    return None


a = read('1.0.3')
b = read('1.0.4')
print(sorted(a), sorted(b))
for f in sorted(set(a) | set(b)):
    if a.get(f) != b.get(f):
        print('==== diff', f)
        for line in difflib.unified_diff(a.get(f, []), b.get(f, []), lineterm='', n=1):
            print(line)

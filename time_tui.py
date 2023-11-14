import subprocess, time, os, pty, fcntl, termios, struct, signal

B = os.path.abspath('./target/release/cockpit-code')

def measure(env_extra, label, reps, cwd, args, timeout_s):
    firsts, draws, sizes = [], [], []
    for i in range(reps):
        env = dict(os.environ); env.update(env_extra)
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 120, 0, 0))
        t0 = time.time()
        p = subprocess.Popen([B]+args, stdin=slave, stdout=slave, stderr=slave, env=env, cwd=cwd, preexec_fn=os.setsid, close_fds=True)
        os.close(slave); os.set_blocking(master, False)
        out = b''; first_t = None; draw_t = None
        deadline = t0 + timeout_s
        while deadline > time.time():
            try:
                chunk = os.read(master, 65536)
            except BlockingIOError:
                time.sleep(0.005)
                if p.poll() is not None and first_t is not None:
                    break
                continue
            except OSError:
                break
            if not chunk:
                break
            now = (time.time()-t0)*1000.0
            if first_t is None:
                first_t = now
            out += chunk
            if draw_t is None and len(out) > 800:
                draw_t = now
            if draw_t is not None and (now-draw_t) > 300:
                break
        if first_t is not None: firsts.append(round(first_t,1))
        if draw_t is not None: draws.append(round(draw_t,1))
        sizes.append(len(out))
        try: os.write(master, b'\x03\x03')
        except OSError: pass
        try:
            p.wait(timeout=6)
        except subprocess.TimeoutExpired:
            try: os.killpg(p.pid, signal.SIGKILL)
            except OSError: pass
            p.wait()
        try: os.close(master)
        except OSError: pass
    print(label, 'first_ms=', firsts, 'draw_ms=', draws, 'bytes=', sizes, flush=True)
    return firsts, draws

if __name__ == '__main__':
    import sys, json, tempfile, shutil, pathlib
    mode = sys.argv[1] if len(sys.argv) > 1 else 'A'
    reps = int(sys.argv[2]) if len(sys.argv) > 2 else 3
    ws = os.path.abspath('.')
    if mode == 'A':
        home = tempfile.mkdtemp(prefix='cc-homeA-')
        cfg = os.path.join(home, 'cfg'); os.makedirs(cfg)
        env = {'COCKPIT_CODE_HOME': cfg, 'HOME': home, 'TERM': 'xterm-256color'}
        env.pop('COLORFGBG', None)
        measure(env, 'A fresh empty cfg theme-auto no-COLORFGBG ws', reps, ws, [], 20)
        print('HOME=', home)
    elif mode == 'B':
        home = tempfile.mkdtemp(prefix='cc-homeB-')
        cfg = os.path.join(home, 'cfg'); os.makedirs(cfg)
        open(os.path.join(cfg,'config.json'),'w').write(json.dumps({'theme':'dark','harnesses':{'enabled':False}}))
        env = {'COCKPIT_CODE_HOME': cfg, 'HOME': home, 'TERM': 'xterm-256color', 'COLORFGBG': '15;0'}
        measure(env, 'B dark harnesses-off COLORFGBG ws', reps, ws, [], 20)
        print('HOME=', home)
    elif mode == 'C':
        home = tempfile.mkdtemp(prefix='cc-homeC-')
        cfg = os.path.join(home, 'cfg'); os.makedirs(cfg)
        open(os.path.join(cfg,'config.json'),'w').write(json.dumps({'theme':'dark','harnesses':{'enabled':True}}))
        env = {'COCKPIT_CODE_HOME': cfg, 'HOME': home, 'TERM': 'xterm-256color', 'COLORFGBG': '15;0'}
        measure(env, 'C dark harnesses-on(real PATH) ws', reps, ws, [], 25)
        print('HOME=', home)
    elif mode == 'D':
        home = tempfile.mkdtemp(prefix='cc-homeD-')
        cfg = os.path.join(home, 'cfg'); os.makedirs(cfg)
        empty = os.path.join(home,'empty'); os.makedirs(empty)
        open(os.path.join(cfg,'config.json'),'w').write(json.dumps({'theme':'dark','harnesses':{'enabled':False}}))
        env = {'COCKPIT_CODE_HOME': cfg, 'HOME': home, 'TERM': 'xterm-256color', 'COLORFGBG': '15;0'}
        measure(env, 'D empty cwd dark harnesses-off', reps, empty, [], 20)
        print('HOME=', home)
    elif mode == 'E':
        # resume the most recent existing HOME passed as env FAKE_HOME
        home = os.environ['FAKE_HOME']; cfg = os.path.join(home,'cfg')
        env = {'COCKPIT_CODE_HOME': cfg, 'HOME': home, 'TERM': 'xterm-256color'}
        env.pop('COLORFGBG', None)
        measure(env, 'E warm same HOME as A (2nd launch) ws', reps, ws, [], 20)

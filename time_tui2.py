import subprocess, time, os, pty, fcntl, termios, struct, signal, sys, json, tempfile, statistics

B = os.path.abspath('./target/release/cockpit-code')
PUSH = b'\x1b[>1u'  # PushKeyboardEnhancementFlags DISAMBIGUATE

def median(xs):
    return round(statistics.median(xs), 1) if xs else None

def run_once(env_extra, cwd, mode, timeout_s=12.0, type_bytes=None, dump_out=None):
    """mode: silent | pda | full | light-osc | dumb
       Returns (first_ms, draw_ms, out_bytes, reply_ms, push_ms, typed_echoed)"""
    env = dict(os.environ); env.update(env_extra)
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 120, 0, 0))
    t0 = time.time()
    def _preexec():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    p = subprocess.Popen([B], stdin=slave, stdout=slave, stderr=slave, env=env, cwd=cwd,
                         preexec_fn=_preexec, close_fds=True)
    os.close(slave); os.set_blocking(master, False)
    out = b''; first_t = None; draw_t = None; push_t = None; reply_t = None
    answered_kbd = False; answered_osc = False; typed_sent = False
    deadline = t0 + timeout_s
    while deadline > time.time():
        # answer terminal queries the moment they appear in the output stream
        if mode != 'silent':
            if b'\x1b[?u' in out and not answered_kbd:
                if mode == 'pda':
                    os.write(master, b'\x1b[?64;1;2;4;6;9;15;18c'); reply_t = (time.time()-t0)*1000.0
                elif mode in ('full', 'light-osc'):
                    os.write(master, b'\x1b[?1u\x1b[?64;1;2;4;6;9;15;18c'); reply_t = (time.time()-t0)*1000.0
                answered_kbd = True
            if mode == 'light-osc' and b'\x1b]11;?' in out and not answered_osc:
                os.write(master, b'\x1b]11;rgb:ffff/ffff/ffff\x07'); answered_osc = True
        if type_bytes is not None and not typed_sent and draw_t is not None:
            os.write(master, type_bytes); typed_sent = True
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
        if push_t is None and PUSH in out:
            push_t = now
        if draw_t is not None and (now-draw_t) > 600:
            break
    if dump_out:
        open(dump_out, 'wb').write(out)
    typed_echoed = (type_bytes in out) if type_bytes else None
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
    return (None if first_t is None else round(first_t,1),
            None if draw_t is None else round(draw_t,1),
            len(out),
            None if reply_t is None else round(reply_t,1),
            None if push_t is None else round(push_t,1),
            typed_echoed)

def scenario(label, mode, term='xterm-256color', colorfgbg='15;0', reps=5, cwd=None,
             theme_setting='dark', type_bytes=None, dump_out=None):
    home = tempfile.mkdtemp(prefix='cc2-')
    cfg = os.path.join(home, 'cfg'); os.makedirs(cfg)
    open(os.path.join(cfg, 'config.json'), 'w').write(json.dumps({'theme': theme_setting}))
    env = {'COCKPIT_CODE_HOME': cfg, 'HOME': home, 'TERM': term}
    if colorfgbg is None:
        env.pop('COLORFGBG', None)
    else:
        env['COLORFGBG'] = colorfgbg
    cwd = cwd or os.path.abspath('.')
    firsts, draws, pushes, replys, echos = [], [], [], [], []
    for _ in range(reps):
        f, d, n, r, pu, e = run_once(env, cwd, mode, type_bytes=type_bytes, dump_out=dump_out)
        if f is not None: firsts.append(f)
        if d is not None: draws.append(d)
        if pu is not None: pushes.append(pu)
        if r is not None: replys.append(r)
        if e is not None: echos.append(e)
    print(f"{label}: first_med={median(firsts)} draws={draws} draw_med={median(draws)} "
          f"push_med={median(pushes)} pushes={pushes} reply_med={median(replys)} "
          f"typed_echoed={echos} bytes_last={n}", flush=True)

if __name__ == '__main__':
    what = sys.argv[1] if len(sys.argv) > 1 else 'all'
    reps = int(sys.argv[2]) if len(sys.argv) > 2 else 5
    if what in ('all', 'base'):
        scenario('silent(auto-theme,COLORFGBG=15;0)', 'silent', reps=reps, theme_setting='auto')
        scenario('pda-only(dark)', 'pda', reps=reps)
        scenario('full(dark)', 'full', reps=reps)
        scenario('silent TERM=dumb(dark)', 'silent', term='dumb', reps=reps)
    if what in ('all', 'theme'):
        scenario('full+lightOSC(auto,noCOLORFGBG)', 'light-osc', reps=reps, colorfgbg=None, theme_setting='auto')
        scenario('silent(auto,noCOLORFGBG)', 'silent', reps=reps, colorfgbg=None, theme_setting='auto')
    if what == 'dumpfull':
        scenario('full(dark) dump', 'full', reps=1, dump_out='dump_full.bin')
    if what in ('all', 'typed'):
        scenario('silent+typed(dark)', 'silent', reps=reps, type_bytes=b'hello-typed-xyz')
        scenario('full+typed(dark)', 'full', reps=reps, type_bytes=b'hello-typed-xyz')

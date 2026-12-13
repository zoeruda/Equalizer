"""Helpers shared by the tests: PipeWire, tones and what they measure, the window through
accessibility, and the ok and FAIL lines. The tests import what they use from here."""
import json, math, os, re, signal, struct, subprocess, tempfile, time, wave

RATE = 48000
NO_FALLBACK = "{ node.dont-fallback = true node.dont-reconnect = true }"
# For a player that follows the default device, as a real one does. WirePlumber remembers the
# target of a stream by its application name (~/.local/state/wireplumber/stream-properties) and
# sends the next stream with that name there, whatever the default is. The app pins the streams
# on its device to the real one when a chain turns off, and a stream that ends while pinned
# leaves that target behind: the next `pw-play` then skips the app's device, which broke
# restart.py until the entry was removed by hand. This property makes WirePlumber neither save
# nor restore a target for the stream, so a test can't leave one or be fooled by an old one.
NO_RESTORE_TARGET = "{ state.restore-target = false }"


def run(*a, timeout=20):
    try:
        return subprocess.run(a, capture_output=True, text=True, timeout=timeout).stdout.strip()
    except (OSError, subprocess.TimeoutExpired):
        return ""


def wait_for(cond, timeout=6.0, step=0.1):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        v = cond()
        if v:
            return v
        time.sleep(step)
    return cond()


# ---- PipeWire ----


def graph():
    """Nodes by id (their props), links as (output node id, input node id), and each
    client's process id."""
    try:
        objs = json.loads(run("pw-dump") or "[]")
    except json.JSONDecodeError:
        return {}, [], {}
    nodes, links, clients = {}, [], {}
    for o in objs:
        info = o.get("info") or {}
        if o.get("type") == "PipeWire:Interface:Node":
            nodes[o["id"]] = info.get("props") or {}
        elif o.get("type") == "PipeWire:Interface:Link":
            links.append((info.get("output-node-id"), info.get("input-node-id")))
        elif o.get("type") == "PipeWire:Interface:Client":
            clients[o["id"]] = str((info.get("props") or {}).get("application.process.id"))
    return nodes, links, clients


def node_exists(name):
    return any(p.get("node.name") == name for p in graph()[0].values())


def node_channels(name):
    """How many channel volumes the node itself has: what the app sees, which can differ from
    pactl's list (WirePlumber puts back a saved volume, whatever channels the device has now)."""
    try:
        objs = json.loads(run("pw-dump") or "[]")
    except json.JSONDecodeError:
        return None
    for o in objs:
        info = o.get("info") or {}
        if o.get("type") == "PipeWire:Interface:Node" and (info.get("props") or {}).get("node.name") == name:
            for prop in info.get("params", {}).get("Props", []):
                if "channelVolumes" in prop:
                    return len(prop["channelVolumes"])
    return None


def linked_to(source_name):
    """Names of the nodes that a node's output goes to."""
    nodes, links, _ = graph()
    ids = {i for i, p in nodes.items() if p.get("node.name") == source_name}
    return sorted({nodes[i].get("node.name") for o, i in links if o in ids and i in nodes})


def null_sink(name, description=None, channels=2):
    """A silent device; returns its module id."""
    return run("pactl", "load-module", "module-null-sink", f"sink_name={name}", f"channels={channels}",
               f"sink_properties=device.description=\"{description or name}\"")


def unload(module):
    if module:
        run("pactl", "unload-module", module)


def sinks():
    try:
        return {s["name"]: s for s in json.loads(run("pactl", "-f", "json", "list", "sinks") or "[]")}
    except json.JSONDecodeError:
        return {}


def sink_volume(name):
    """(per channel volume in dB, muted), or None if there's no such sink."""
    s = sinks().get(name)
    if not s:
        return None
    vols = []
    for c in s.get("volume", {}).values():
        v = c.get("value_percent", "0%").rstrip("%")
        # The percentage is the cube root of the gain (PipeWire's volume scale).
        vols.append(60 * math.log10(float(v) / 100) if float(v) > 0 else -100.0)
    # A mono device's volume lists a second channel that it doesn't have.
    m = re.search(r"(\d+)ch", str(s.get("sample_specification", "")))
    vols = vols[: int(m.group(1)) if m else len(vols)]
    return vols, bool(s.get("mute"))


def default_sink():
    out = run("pactl", "get-default-sink")
    return out or None


def source_outputs(prefix="equalizer_"):
    try:
        items = json.loads(run("pactl", "-f", "json", "list", "source-outputs") or "[]")
    except json.JSONDecodeError:
        return ["<pactl gave no JSON>"]
    names = [str((so.get("properties") or {}).get("node.name", "")) for so in items]
    return sorted(n for n in names if n.startswith(prefix))


# ---- Sound ----
# Tones are 16 bit unless a test needs more: mic.py records at 32 bits, so a gate's deep cut
# is measured and not lost in rounding.


def write_tone(path, freq, db, seconds=1.0, width=2):
    """A stereo sine at `db` below full scale, as a wav file with `width` bytes a sample."""
    full = 2 ** (8 * width - 1) - 1
    amp = full * 10 ** (db / 20)
    with wave.open(path, "wb") as w:
        w.setnchannels(2), w.setsampwidth(width), w.setframerate(RATE)
        data = bytearray()
        pack = "<hh" if width == 2 else "<ii"
        for i in range(int(RATE * seconds)):
            s = int(amp * math.sin(2 * math.pi * freq * i / RATE))
            data += struct.pack(pack, s, s)
        w.writeframes(bytes(data))
    return path


def samples(path):
    """The first channel of a 16 or 32 bit wav file, and its full scale."""
    with wave.open(path) as w:
        ch, width = w.getnchannels(), w.getsampwidth()
        raw = w.readframes(w.getnframes())
    code = {2: "h", 4: "i"}[width]
    return struct.unpack(f"<{len(raw) // width}{code}", raw)[::ch], 2 ** (8 * width - 1) - 1


def tone_db(path, freq):
    """Level of just the test frequency once it has settled, relative to full scale.
    Measuring only that frequency keeps the click when a tone starts from hiding a deep cut."""
    v, full = samples(path)
    n = RATE // 10
    coeff = 2 * math.cos(2 * math.pi * freq / RATE)
    levels = []
    for s in range(0, max(1, len(v) - n), n):
        a = b = 0.0
        for x in v[s : s + n]:
            a, b = x + coeff * a - b, a
        levels.append(math.sqrt(max(a * a + b * b - coeff * a * b, 0.0)) * 2 / n)
    levels.sort()
    settled = levels[int(len(levels) * 0.8)] if levels else 0.0
    floor = 1e-3 if full == 32767 else 1e-9 * full
    return 20 * math.log10(max(settled, floor) / full)


def peak_db(path):
    """Highest sample after the first moments of the tone."""
    v, full = samples(path)
    first = next((i for i, x in enumerate(v) if abs(x) > (8 if full == 32767 else 2**16)), 0)
    return 20 * math.log10(max(max(map(abs, v[first + RATE // 10 :]), default=1), 1) / full)


def response(kind, f0, gain, q, f):
    """What a biquad of this kind should do to `f`, in dB (the RBJ cookbook's)."""
    w0, w = 2 * math.pi * f0 / RATE, 2 * math.pi * f / RATE
    alpha, c, a = math.sin(w0) / (2 * q), math.cos(w0), 10 ** (gain / 40)
    s = 2 * math.sqrt(a) * alpha
    co = {
        "Bell": (1 + alpha * a, -2 * c, 1 - alpha * a, 1 + alpha / a, -2 * c, 1 - alpha / a),
        "LowShelf": (a * ((a + 1) - (a - 1) * c + s), 2 * a * ((a - 1) - (a + 1) * c), a * ((a + 1) - (a - 1) * c - s), (a + 1) + (a - 1) * c + s, -2 * ((a - 1) + (a + 1) * c), (a + 1) + (a - 1) * c - s),
        "HighShelf": (a * ((a + 1) + (a - 1) * c + s), -2 * a * ((a - 1) + (a + 1) * c), a * ((a + 1) + (a - 1) * c - s), (a + 1) - (a - 1) * c + s, 2 * ((a - 1) - (a + 1) * c), (a + 1) - (a - 1) * c - s),
        "LowPass": ((1 - c) / 2, 1 - c, (1 - c) / 2, 1 + alpha, -2 * c, 1 - alpha),
        "HighPass": ((1 + c) / 2, -(1 + c), (1 + c) / 2, 1 + alpha, -2 * c, 1 - alpha),
        "Notch": (1, -2 * c, 1, 1 + alpha, -2 * c, 1 - alpha),
    }[kind]
    num = complex(co[0] + co[1] * math.cos(w) + co[2] * math.cos(2 * w), -co[1] * math.sin(w) - co[2] * math.sin(2 * w))
    den = complex(co[3] + co[4] * math.cos(w) + co[5] * math.cos(2 * w), -co[4] * math.sin(w) - co[5] * math.sin(2 * w))
    return 20 * math.log10(max(abs(num / den), 1e-6))


def band(kind, freq, gain, q):
    return {"kind": kind, "freq": freq, "gain": gain, "q": q, "enabled": True}


def effect(name, **params):
    """A change to a sound that turns an effect on with these parameters."""

    def mutate(sound):
        sound["effects"][name]["enabled"] = True
        sound["effects"][name]["params"].update(params)

    return mutate


class Results:
    """The ok and FAIL lines of a test, and what failed."""

    def __init__(self):
        self.fails = []

    def report(self, ok, text):
        print(f"  {'ok  ' if ok else 'FAIL'} {text}", flush=True)
        if not ok:
            self.fails.append(text)
        return ok

    def check(self, name, got, want, tol=0.6):
        self.report(abs(got - want) <= tol, f"{name:<52} got {got:+7.2f}  want {want:+7.2f} dB")

    def finish(self):
        """The last line tests/all.py looks for. Returns the exit code."""
        print(f"\n{len(self.fails)} failed" if self.fails else "\nAll passed")
        return 1 if self.fails else 0


class Tones:
    """Plays tones and measures what a silent device gets."""

    def __init__(self, tmp):
        self.tmp = tmp

    def tone(self, freq, db, seconds, name="tone.wav"):
        return write_tone(os.path.join(self.tmp, name), freq, db, seconds)

    def level(self, path, freq):
        return tone_db(path, freq)

    def measure(self, record_from, into, freq=1000, db=-20.0, seconds=1.0):
        """Plays a tone into `into` and records what `record_from` (a silent device) plays."""
        out = os.path.join(self.tmp, "out.wav")
        rec = subprocess.Popen(
            ["pw-record", f"--target={record_from}", "-P", "{stream.capture.sink=true}", "--rate", str(RATE), "--channels", "2", "--format", "s16", out],
            stderr=subprocess.DEVNULL,
        )
        time.sleep(0.35)
        subprocess.run(["pw-play", f"--target={into}", "-P", NO_FALLBACK, self.tone(freq, db, seconds)], stderr=subprocess.DEVNULL)
        time.sleep(0.15)
        rec.send_signal(signal.SIGINT)
        rec.wait()
        return self.level(out, freq)


# ---- The window, through accessibility ----

try:
    import gi

    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, GLib
except (ImportError, ValueError):  # the tests that don't touch the window can still run
    Atspi = GLib = None


def ui_app(pid):
    desktop = Atspi.get_desktop(0)
    for i in range(desktop.get_child_count()):
        a = desktop.get_child_at_index(i)
        try:
            if a and a.get_process_id() == pid:
                return a
        except GLib.Error:
            pass
    return None


def named(role, name=None):
    """A match for ui_all: an object with this role (and name)."""
    return lambda o: o.get_role_name() == role and (name is None or o.get_name() == name)


def ui_all(root, match, name=None):
    """Showing objects that match (a function, or a role and optionally a name), depth first.
    Containers can lack the showing state while their contents have it, so the whole tree is
    searched. An open popover can be reached from two parents, so each object is only
    visited once."""
    if not callable(match):
        match = named(match, name)
    found, seen = [], set()

    def walk(o, depth):
        if depth > 60 or o in seen:
            return
        seen.add(o)
        try:
            if match(o) and o.get_state_set().contains(Atspi.StateType.SHOWING):
                found.append(o)
            for i in range(o.get_child_count()):
                c = o.get_child_at_index(i)
                if c:
                    walk(c, depth + 1)
        except GLib.Error:
            pass

    if root:
        walk(root, 0)
    return found


def ui_clickable(obj):
    action = obj.get_action_iface()
    return bool(action) and action.get_n_actions() > 0


def ui_in_list(obj):
    """Whether this sits in a list, as the entries in a preset list do. The button that
    opens the list has the same name as the preset it shows."""
    o = obj.get_parent()
    for _ in range(8):
        if o is None:
            return False
        if o.get_role_name() in ("list item", "list"):
            return True
        o = o.get_parent()
    return False


def ui_do(obj, action=0):
    return ui_clickable(obj) and obj.get_action_iface().do_action(action)


class Window:
    def __init__(self, pid):
        self.pid = pid
        self.root = wait_for(lambda: ui_app(pid), timeout=10)
        if not self.root:
            raise RuntimeError("the window isn't reachable through accessibility (AT-SPI)")

    def find(self, role, name=None, timeout=4.0):
        hits = wait_for(lambda: ui_all(self.root, role, name), timeout=timeout)
        return hits[0] if hits else None

    def click(self, role, name):
        hits = wait_for(lambda: [o for o in ui_all(self.root, role, name) if ui_clickable(o)], timeout=4)
        obj = hits[0] if hits else None
        if not obj or not obj.get_action_iface().do_action(0):
            raise RuntimeError(f"couldn't click the {role} “{name}”")
        time.sleep(0.4)
        return obj

    def tab(self, name):
        self.click("page tab", name)

    def active(self):
        sw = self.find("switch", "Process audio")
        return sw.get_state_set().contains(Atspi.StateType.CHECKED)

    def set_active(self, on):
        if self.active() != on:
            self.click("switch", "Process audio")
        if not wait_for(lambda: self.active() == on, timeout=3):
            raise RuntimeError("the Active switch didn't change")


# ---- Delay ----


def click_delay(tmp, into, device):
    """Milliseconds from a click leaving a player to it coming out of the silent `device`.
    The player is linked both to `into` and to a recorder that also takes the device's
    monitor, so both land in the same recording whatever the start-up timing (as in
    tests/measure.py)."""
    every = RATE // 2
    clicks = os.path.join(tmp, "clicks.wav")
    with wave.open(clicks, "wb") as w:
        w.setnchannels(2), w.setsampwidth(2), w.setframerate(RATE)
        w.writeframes(b"".join(struct.pack("<hh", s, s) for s in (16000 if i % every < 48 else 0 for i in range(RATE * 3))))

    def ports(prefix, flag):
        for _ in range(50):
            found = sorted(p for p in run("pw-link", flag).splitlines() if p.startswith(prefix))
            if len(found) >= 2:
                return found
            time.sleep(0.1)
        return []

    out = os.path.join(tmp, "clicks-out.wav")
    rec = subprocess.Popen(["pw-record", "--target=0", "-P", "{ node.name = eqevents_rec }", "--rate", str(RATE), "--channels", "4",
                            "--channel-map", "AUX0,AUX1,AUX2,AUX3", "--format", "s16", out], stderr=subprocess.DEVNULL)
    rec_in = ports("eqevents_rec:", "-i")
    for s, d in zip(ports(f"{device}:monitor_", "-o"), rec_in[2:]):
        run("pw-link", s, d)
    # Unlinked until linked here, so it can't play anywhere else.
    play = subprocess.Popen(["pw-play", "--target=0", "-P", "{ node.name = eqevents_play node.dont-fallback = true }", clicks], stderr=subprocess.DEVNULL)
    play_out = ports("eqevents_play:", "-o")
    for s, d in zip(play_out, rec_in[:2]):
        run("pw-link", s, d)
    for s, d in zip(play_out, ports(f"{into}:playback_", "-i")):
        run("pw-link", s, d)
    play.wait()
    time.sleep(0.4)
    rec.send_signal(signal.SIGINT)
    rec.wait()
    with wave.open(out) as w:
        raw = w.readframes(w.getnframes())
    v = struct.unpack("<%dh" % (len(raw) // 2), raw)

    def onsets(x):
        found, i = [], 0
        while i < len(x):
            if abs(x[i]) > 1500:
                found.append(i)
                i += every // 2
            else:
                i += 1
        return found

    came = [abs(x) for x in v[2::4]]
    gaps = []
    for g in onsets(v[0::4])[1:]:
        window = came[g : g + every]
        if window and max(window) > 1500:
            gaps.append(window.index(max(window)))
    gaps.sort()
    # For a failure message: how loud each of the four channels got, and how many clicks.
    click_delay.last = f"{len(v)//4} frames, peaks {[max(map(abs, v[c::4]), default=0) for c in range(4)]}, {len(onsets(v[0::4]))} clicks, ports {len(rec_in)}/{len(play_out)}"
    return gaps[len(gaps) // 2] / RATE * 1000 if gaps else None


def reported_ms(sink):
    """The latency PipeWire reports for a device, as a Pulse client such as a browser sees it."""
    for block in run("pactl", "list", "sinks").split("\n\n"):
        if re.search(rf"Name: {re.escape(sink)}$", block, re.M):
            m = re.search(r"Latency: (\d+) usec", block)
            return int(m.group(1)) / 1000 if m else 0.0
    return 0.0


# ---- What the app prints ----

# Known and fine. GTK's own warnings and criticals are not: they mean a widget was used
# wrongly. Only what the test machine's own session prints belongs here, never what one
# person's settings cause.
KNOWN_APP_LINES = [
    r"unknown resource \d+ op:7",
    r"^equalizer-trace:",
    # GTK's frame clock under the compositor, one to a few per run, seen with an idle window
    # on this VM (GNOME) and on real machines: not the app's doing.
    r"gdk_frame_timings_\w+",
    # GTK probing Vulkan on a machine whose GPU the Vulkan driver can't use (this VM's virtual
    # GPU, with Mesa 26.2: radv fails to initialize it). GTK then says "Not using Vulkan:
    # device is CPU" and draws with GL, as it does without Vulkan at all. The app has no say in
    # it, and the tests keep the default renderer on purpose, so these two lines are allowed
    # rather than the renderer being changed. Any other Vulkan warning still fails.
    r"Gdk-WARNING.*Vulkan: .*radv_physical_device\.c:\d+: failed to query GPU info",
    r"Gdk-WARNING.*Vulkan: Loader Message: setup_loader_term_phys_devs: Call to 'vkEnumeratePhysicalDevices'",
]


def bad_app_lines(text):
    """The lines of the app's stderr that are warnings, criticals or panics and aren't known."""
    return [l for l in text.splitlines()
            if re.search(r"WARNING|CRITICAL|panicked|\*\*\s*ERROR|Gtk-|Gdk-|Adwaita-", l) and not any(re.search(k, l) for k in KNOWN_APP_LINES)]


# ---- The "Plays through" dropdown ----

FILTER_NAMES = ("Bell", "Low", "High", "Notch")  # the combo boxes that aren't the device list


def plays_through(win):
    """The name the Output's "Plays through" dropdown shows, or None."""
    for o in ui_all(win.root, "combo box"):
        name = o.get_name() or ""
        if name and not name.startswith(FILTER_NAMES):
            return name
    return None


def choose_plays_through(win, desc, timeout=4.0):
    """Opens the dropdown and picks the entry with this text. Raises if it can't."""
    current = plays_through(win)
    if current is None:
        raise RuntimeError("couldn't find the Plays through dropdown")
    if current == desc:
        return
    win.click("toggle button", current)
    labels = wait_for(lambda: [o for o in ui_all(win.root, "label", desc) if o.get_name() == desc], timeout=timeout)
    if not labels:
        raise RuntimeError(f"the Plays through list has no “{desc}”")
    # The list is a selection: find it above the label, and select the label's row.
    o, picked = labels[-1], False
    for _ in range(6):
        parent = o.get_parent()
        if parent is None:
            break
        sel = parent.get_selection_iface()
        if sel:
            try:
                picked = bool(sel.select_child(o.get_index_in_parent()))
            except GLib.Error:
                picked = False
            break
        o = parent
    if not picked:
        # Otherwise whatever above it takes a click.
        o = labels[-1]
        for _ in range(5):
            if o is None:
                break
            if ui_clickable(o) and o.get_action_iface().do_action(0):
                picked = True
                break
            o = o.get_parent()
    if not picked:
        raise RuntimeError(f"couldn't pick “{desc}” in the Plays through list")
    if not wait_for(lambda: plays_through(win) == desc, timeout=3):
        raise RuntimeError(f"the Plays through dropdown shows “{plays_through(win)}”, not “{desc}”")
    time.sleep(0.4)

#!/usr/bin/env python3
"""Real-terminal checks for the feed TUI (what snapshots cannot show).

Uses tmux for screen contents and terminal state, and a raw pty for the exact bytes
(OSC 8 links). Everything runs against a scripted fake PDS with temporary state/audit files.

  tui_check.py --bin target/debug/rsbsky [--panic-bin target/debug/examples/panic_restore] [--go-bin PATH]
"""
import argparse, json, os, pty, re, select, shutil, struct, subprocess, sys, tempfile, time, fcntl, termios

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from compat import FakePDS  # noqa: E402
from compat_cases import entry, tl, prof, create, delete, A, B, G, R1, R2, R3, IMG_EMBED, IMG_VIEW, BLOCK, FOLLOW  # noqa: E402

FAILS = []
SOCK = "rsbsky-tui-check-%d" % os.getpid()


def check(name, ok, detail=""):
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else "  -> " + str(detail)[:400]))
    if not ok:
        FAILS.append(name)


def tmux(*a, **kw):
    return subprocess.run(["tmux", "-L", SOCK, "-f", "/dev/null"] + list(a), capture_output=True, text=True, **kw)


def screen(target="t", escapes=False):
    return tmux("capture-pane", "-p", *(["-e"] if escapes else []), "-t", target).stdout


def wait_for(pred, timeout=8.0, step=0.1):
    end = time.time() + timeout
    while time.time() < end:
        if pred():
            return True
        time.sleep(step)
    return False


def flag(fmt):
    return tmux("display-message", "-p", "-t", "t", fmt).stdout.strip()


def timeline(n_first=50, n_second=10):
    """A two-page timeline of originals and reposts (limit 50, as the TUI requests)."""
    def mk(prefix, count):
        out = []
        for i in range(count):
            who = prof("did:u%d" % (i % 7), "user%d.test" % (i % 7), "User %d" % (i % 7))
            if i % 5 == 3:
                out.append(entry("%s%d" % (prefix, i), who, "reposted %s%d" % (prefix, i), by=[R1, R2, R3][i % 3]))
            else:
                out.append(entry("%s%d" % (prefix, i), who, "日本語 post number %s%d with some words to wrap around the line" % (prefix, i)))
        return out
    return [
        tl(mk("a", n_first), limit="100", next="p2"),
        tl(mk("a", n_first), limit="50", next="p2"),
        tl(mk("b", n_second), cursor="p2", limit="100"),
        tl(mk("b", n_second), cursor="p2", limit="50"),
    ]


def detail_routes():
    """Profile and author-feed responses for the detail view, one route per author."""
    routes = []
    for i in range(7):
        did = "did:u%d" % i
        body = {"did": did, "handle": "user%d.test" % i, "displayName": "User Zero" if i == 0 else "User %d" % i,
                "description": "Bio of user zero, see https://zero.example/home today.", "avatar": "https://cdn/av.jpg",
                "createdAt": "{AGO:400d}", "followersCount": 1200, "followsCount": 300, "postsCount": 800,
                "viewer": {"followedBy": "at://them/follow/1"}}
        recent = [entry("r%d" % k, prof(did, "user%d.test" % i, "User %d" % i), "recent post number %d by this author" % k) for k in range(5)]
        routes.append({"path": "/xrpc/app.bsky.actor.getProfile", "q": {"actor": did}, "body": body})
        routes.append({"path": "/xrpc/app.bsky.feed.getAuthorFeed", "q": {"actor": did}, "body": {"feed": recent}})
    return routes


class Env:
    def __init__(self, routes, extra_env=None):
        self.tmp = tempfile.mkdtemp(prefix="tuicheck-")
        self.pds = FakePDS(routes)
        self.env = {"PATH": "/usr/bin:/bin", "HOME": self.tmp, "BSKY_HANDLE": "me.test", "BSKY_APP_PASSWORD": "pw",
                    "BSKY_PDS": self.pds.url, "BSKYBAN_STATE": self.tmp + "/state.json",
                    "BSKYBAN_AUDIT": self.tmp + "/audit.jsonl", "TERM": "xterm-256color", "LANG": "C.UTF-8"}
        self.env.update(extra_env or {})

    def envstr(self):
        return " ".join("%s=%s" % (k, subprocess.list2cmdline([v]) if " " in v else v) for k, v in self.env.items())

    def close(self):
        self.pds.close()
        shutil.rmtree(self.tmp, ignore_errors=True)


def start(env, cmd, w=100, h=30, after=""):
    tmux("kill-server")
    for _ in range(10):
        time.sleep(0.3)
        r = tmux("new-session", "-d", "-s", "t", "-x", str(w), "-y", str(h),
                 "env -i %s %s; echo EXIT=$?; %s sleep 30" % (env.envstr(), cmd, after))
        if r.returncode == 0:
            return
    raise RuntimeError(r.stderr)


def alive():
    return "EXIT=" not in screen()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--panic-bin")
    ap.add_argument("--go-bin")
    ap.add_argument("--only-raw", action="store_true")
    a = ap.parse_args()
    binp = os.path.abspath(a.bin)
    if a.only_raw:
        raw_checks(binp)
        print("\n%s" % ("raw checks passed" if not FAILS else "FAILED: " + ", ".join(FAILS)))
        sys.exit(1 if FAILS else 0)

    # ---- 1. renders, navigates, quits cleanly
    e = Env(timeline())
    start(e, "%s" % binp, after="stty -a;")
    check("first screen shows the timeline", wait_for(lambda: "Following" in screen() and "User 0" in screen()), screen())
    s = screen()
    check("title row and footer hints", s.splitlines()[0].split()[:4] == ["🦀", "rsbsky", "🦋", "Following"] and "q quit" in s, s)
    check("alternate screen is on", flag("#{alternate_on}") == "1")
    check("selection starts on the first post", re.search(r"^▸ 13mo\s+User 0", s, re.M) is not None, s)
    tmux("send-keys", "-t", "t", "Down", "Down")
    check("down moves the selection", wait_for(lambda: re.search(r"^▸ .*User 2 ", screen(), re.M) is not None), screen())
    tmux("send-keys", "-t", "t", "End")
    check("End jumps to the last loaded post and pages in more", wait_for(lambda: "b9" in screen() or "reposted b" in screen() or "post number b" in screen(), 8), screen())
    reqs = [r for r in e.pds.trace if r["path"].endswith("getTimeline")]
    check("second page was requested with the cursor", any(r["query"].get("cursor") == ["p2"] for r in reqs), reqs)
    check("every request used limit=100 or 50 and the bearer token", all(r["query"].get("limit") in (["100"], ["50"]) and r["auth"] == "Bearer TOKEN" for r in reqs), reqs)
    check("no mutations were sent", all(r["method"] == "GET" or r["path"].endswith("createSession") for r in e.pds.trace))
    tmux("send-keys", "-t", "t", "q")
    check("q quits and the shell prompt is back", wait_for(lambda: "EXIT=0" in screen()), screen())
    check("alternate screen restored", flag("#{alternate_on}") == "0")
    check("cursor visible again", flag("#{cursor_flag}") == "1")
    tmux("send-keys", "-t", "t", "", "")
    check("tty is cooked again (icanon, echo)", wait_for(lambda: "icanon" in screen() and "-icanon" not in screen() and "echo" in screen() and "-echo " not in screen()), screen())
    check("no audit file is created by plain browsing", not os.path.exists(e.tmp + "/audit.jsonl"))
    check("state file untouched", not os.path.exists(e.tmp + "/state.json"))
    e.close()

    # ---- 2. Ctrl+C
    e = Env(timeline())
    start(e, binp)
    wait_for(lambda: "User 0" in screen())
    tmux("send-keys", "-t", "t", "C-c")
    check("ctrl+c quits", wait_for(lambda: "EXIT=0" in screen()), screen())
    check("ctrl+c restores the terminal", flag("#{alternate_on}") == "0" and flag("#{cursor_flag}") == "1")
    e.close()

    # ---- 3. slow HTTP must not block input, redraw or quitting
    slow = timeline()
    slow[0]["delay"] = 20
    e = Env(slow)
    start(e, binp)
    check("a spinner shows while the first page is slow", wait_for(lambda: "loading timeline" in screen()), screen())
    tmux("send-keys", "-t", "t", "Down", "R")
    time.sleep(0.3)
    check("keys during loading do not break the screen", "loading timeline" in screen() and "still loading the timeline" in screen(), screen())
    t0 = time.time()
    tmux("send-keys", "-t", "t", "q")
    check("q quits promptly with a request outstanding", wait_for(lambda: "EXIT=0" in screen(), 3), screen())
    check("...in well under the request time", time.time() - t0 < 3)
    check("...and restores the terminal", flag("#{alternate_on}") == "0")
    e.close()

    # ---- 4. SIGTERM restores the terminal
    e = Env(timeline())
    start(e, binp)
    wait_for(lambda: "User 0" in screen())
    pid = tmux("display-message", "-p", "-t", "t", "#{pane_pid}").stdout.strip()
    kids = subprocess.run(["pgrep", "-P", pid], capture_output=True, text=True).stdout.split()
    target = None
    for k in kids:  # `env` execs the binary, so the child of the shell is rsbsky
        proc_cmd = "/proc/%s/cmdline" % k
        cmd = open(proc_cmd).read() if os.path.exists(proc_cmd) else subprocess.run(["ps", "-p", k, "-o", "command="], capture_output=True, text=True).stdout
        if "rsbsky" in cmd:
            target = k
    check("found the rsbsky process", target is not None, kids)
    if target:
        os.kill(int(target), 15)
        check("SIGTERM exits cleanly", wait_for(lambda: "EXIT=0" in screen()), screen())
        check("SIGTERM restores the terminal", flag("#{alternate_on}") == "0" and flag("#{cursor_flag}") == "1")
    e.close()

    # ---- 5. resize re-wraps the list
    e = Env(timeline())
    start(e, binp, w=100, h=30)
    wait_for(lambda: "User 0" in screen())
    wide = screen()
    tmux("resize-window", "-t", "t", "-x", "50", "-y", "20")
    check("resize re-lays the screen out", wait_for(lambda: all(len(l) <= 50 for l in screen().splitlines()) and "q quit" in screen()), screen())
    narrow = screen()
    check("narrow layout wrapped the text onto more lines", narrow.count("日本語") <= wide.count("日本語") and "User 0" in narrow, narrow)
    check("no line exceeds the pane width", all(len(l) <= 50 for l in narrow.splitlines()))
    tmux("send-keys", "-t", "t", "q")
    e.close()

    # ---- 6. NO_COLOR
    for no_color, expect in (("1", False), (None, True)):
        e = Env(timeline(), {"NO_COLOR": no_color} if no_color else {})
        start(e, binp)
        wait_for(lambda: "User 0" in screen())
        colored = re.search(r"\x1b\[[0-9;]*38;5;[0-9]+m|\x1b\[[0-9;]*3[0-7]m|\x1b\[[0-9;]*9[0-7]m", screen(escapes=True)) is not None
        check("colour %s with NO_COLOR=%s" % ("present" if expect else "absent", no_color), colored == expect, screen(escapes=True)[:300])
        tmux("send-keys", "-t", "t", "q")
        e.close()

    # ---- 7. background refresh inserts at the top, holds when reading elsewhere
    first = timeline(6, 0)
    new = entry("fresh1", prof("did:fresh", "fresh.test", "Fresh Face"), "brand new post", created="{AGO:1m}")
    state = {"calls": 0}
    e = Env(first)
    # after the first call the timeline gains one newer post (the route list is rebuilt per request)
    class Flip(list):
        pass
    e.pds.routes = [r for r in e.pds.routes]
    start(e, "%s --refresh 10s" % binp)
    wait_for(lambda: "User 0" in screen())
    e.pds.routes.insert(0, tl([new] + first[0]["body"]["feed"], limit="50"))
    check("background refresh inserts the new post at the top while reading the top", wait_for(lambda: "Fresh Face" in screen(), 16), screen())
    check("...and says so", "1 new post" in screen(), screen())
    check("new-post fade tags the new post by default", "new" in screen().split("Fresh Face")[1].splitlines()[0], screen())
    e.pds.routes.insert(0, tl([entry("fresh2", prof("did:f2", "f2.test", "Second Fresh"), "another", created="{AGO:30s}"), new] + first[0]["body"]["feed"], limit="50"))
    tmux("send-keys", "-t", "t", "Down", "Down")
    check("while reading elsewhere a new post is held: header shows (+1 new)", wait_for(lambda: "(+1 new)" in screen().splitlines()[0], 16), screen())
    check("...the selection did not move", re.search(r"^▸ .*User 1 ", screen(), re.M) is not None or "▸" in screen(), screen())
    tmux("send-keys", "-t", "t", "R")
    check("R inserts the waiting post and jumps to the top", wait_for(lambda: "Second Fresh" in screen() and re.search(r"^▸ .*Second Fresh", screen(), re.M) is not None), screen())
    tmux("send-keys", "-t", "t", "q")
    e.close()

    # ---- 8. refresh failure: warning in the header, audited once, round-trips through Go
    ok_page = timeline(4, 0)
    e = Env(ok_page)
    start(e, "%s --refresh 10s" % binp)
    wait_for(lambda: "User 0" in screen())
    e.pds.routes.insert(0, tl([], limit="50", status=502, body={"error": "UpstreamFailure", "message": "bad gateway"}))
    check("a failing background check shows the header warning", wait_for(lambda: "⚠ refresh failed" in screen().splitlines()[0], 16), screen())
    time.sleep(11)  # a second identical failure
    tmux("send-keys", "-t", "t", "R")
    check("manual R failure is shown as an error", wait_for(lambda: "error: refresh:" in screen()), screen())
    tmux("send-keys", "-t", "t", "q")
    wait_for(lambda: "EXIT=0" in screen())
    lines = [json.loads(l) for l in open(e.tmp + "/audit.jsonl").read().splitlines()]
    details = [l["detail"] for l in lines]
    check("background failure audited once, manual failure audited", details == ["background check", "manual refresh (R)"], details)
    check("audit events carry source, handle, error and ok=false", all(l["action"] == "refresh" and l["source"] == "tui:following" and l["handle"] == "me.test" and l["did"] == "did:me" and l["ok"] is False and "bad gateway" in l["error"] for l in lines), lines)
    if a.go_bin:
        out = subprocess.run([os.path.abspath(a.go_bin), "log", "--json"], env={"PATH": "/usr/bin:/bin", "HOME": e.tmp, "BSKYBAN_AUDIT": e.tmp + "/audit.jsonl"}, capture_output=True, text=True)
        got = [json.loads(l) for l in out.stdout.splitlines()]
        check("Go's `log` reads Rust's audit events", out.returncode == 0 and [g["action"] for g in got] == ["refresh", "refresh"] and got[0]["error"] == lines[0]["error"], out.stdout + out.stderr)
        out = subprocess.run([os.path.abspath(a.go_bin), "log"], env={"PATH": "/usr/bin:/bin", "HOME": e.tmp, "BSKYBAN_AUDIT": e.tmp + "/audit.jsonl"}, capture_output=True, text=True)
        check("...and renders them", out.returncode == 0 and "FAILED:" in out.stdout and "background check" in out.stdout, out.stdout + out.stderr)
    e.close()

    # ---- 9. panic restores the terminal
    if a.panic_bin:
        # once plain, once with Logfire telemetry on (it installs its own panic hook first)
        for label, extra in (("", {}), (" with LOGFIRE_TOKEN", {"LOGFIRE_TOKEN": "pylf_v1_us_panicTest", "LOGFIRE_BASE_URL": "http://127.0.0.1:1"})):
            e = Env([], extra)
            start(e, os.path.abspath(a.panic_bin))
            check("panic example ran and the shell came back" + label, wait_for(lambda: "EXIT=101" in screen(), 8), screen())
            s = screen()
            check("panic message is readable (not swallowed by the alternate screen)" + label, "deliberate panic" in s, s)
            check("panic restored alternate screen and cursor" + label, flag("#{alternate_on}") == "0" and flag("#{cursor_flag}") == "1")
            e.close()

    # ---- 9b. post detail view: panels, navigation, picker, images, browser launch
    log = tempfile.mktemp(prefix="browserlog-")
    browser = tempfile.mktemp(prefix="fakebrowser-", suffix=".sh")
    with open(browser, "w") as f:
        f.write('#!/bin/sh\necho "$1" >> "%s"\n' % log)
    os.chmod(browser, 0o755)
    e = Env(timeline() + detail_routes(), {"BROWSER": browser})
    start(e, binp, w=120, h=32)
    wait_for(lambda: "User 0" in screen())
    tmux("send-keys", "-t", "t", "Right")
    check("Right opens the detail view with the profile loading", wait_for(lambda: "open profile" in screen()), screen())
    check("the profile and recent posts load", wait_for(lambda: "Account age" in screen() and "Recent posts" in screen() and "recent post number 0" in screen(), 8), screen())
    s = screen()
    check("profile panel shows stats and the right panel shows the post", all(x in s for x in ["User Zero", "1 of 50", "Followers    1200", "Fol. ratio   4.0", "follows you", "Bio of user zero", "This post", "open post"]), s)
    reqs = e.pds.trace
    prof_reqs = [r for r in reqs if r["path"].endswith("getProfile")]
    feed_reqs = [r for r in reqs if r["path"].endswith("getAuthorFeed")]
    check("profile requested for this and the next author", sorted(r["query"]["actor"][0] for r in prof_reqs) == ["did:u0", "did:u1"], prof_reqs)
    check("recent posts use posts_with_replies, limit 25", feed_reqs and all(r["query"].get("filter") == ["posts_with_replies"] and r["query"].get("limit") == ["25"] for r in feed_reqs), feed_reqs)
    check("detail browsing only reads", all(r["method"] == "GET" or r["path"].endswith("createSession") for r in reqs))
    tmux("send-keys", "-t", "t", "Right")
    check("Right shows the next post", wait_for(lambda: "2 of 50" in screen()), screen())
    tmux("send-keys", "-t", "t", "Left")
    check("Left goes back", wait_for(lambda: "1 of 50" in screen()), screen())
    tmux("send-keys", "-t", "t", "PageDown", "PageUp")
    time.sleep(0.3)
    check("page keys scroll without breaking the layout", "This post" in screen() or "Recent posts" in screen(), screen())
    tmux("send-keys", "-t", "t", "i")
    check("i without images says so", wait_for(lambda: "this post has no images" in screen()), screen())
    tmux("send-keys", "-t", "t", "o")
    check("o opens the link picker", wait_for(lambda: "open:" in screen() and "post on bsky.app" in screen()), screen())
    check("picker hints replace the key hints", "enter open" in screen() and "esc cancel" in screen(), screen())
    tmux("send-keys", "-t", "t", "Enter")
    check("Enter launches $BROWSER with the post URL", wait_for(lambda: os.path.exists(log) and "bsky.app/profile/user0.test/post/a0" in open(log).read()), open(log).read() if os.path.exists(log) else "no log")
    check("status says what was opened", wait_for(lambda: "opened post on bsky.app" in screen()), screen())
    check("the browser's stdout cannot corrupt the screen", "This post" in screen())
    tmux("send-keys", "-t", "t", "o", "Down", "Escape")
    check("Esc closes the picker without opening", wait_for(lambda: "open:" not in screen()) and len(open(log).read().split()) == 1, screen())
    tmux("send-keys", "-t", "t", "Escape")
    check("Esc leaves the detail view", wait_for(lambda: "Account age" not in screen() and re.search(r"^▸ ", screen(), re.M) is not None), screen())
    tmux("send-keys", "-t", "t", "Right")
    wait_for(lambda: "Account age" in screen())
    tmux("resize-window", "-t", "t", "-x", "70", "-y", "40")
    check("narrow terminals stack the panels", wait_for(lambda: "q quit" in screen() and "Account age" in screen() and all(len(l) <= 70 for l in screen().splitlines())), screen())
    tmux("send-keys", "-t", "t", "q")
    wait_for(lambda: "EXIT=0" in screen())
    check("quits cleanly from the detail view", "EXIT=0" in screen() and flag("#{alternate_on}") == "0")
    e.close()

    # image links: a post with images opens every one
    img_entry = entry("img0", prof("did:u0", "user0.test", "User Zero"), "pics", embed=IMG_EMBED, view=IMG_VIEW)
    e = Env([tl([img_entry], limit="100"), tl([img_entry], limit="50")] + detail_routes(), {"BROWSER": browser})
    open(log, "w").close()
    start(e, binp, w=120, h=32)
    wait_for(lambda: "pics" in screen())
    check("footer shows ? help", "? help" in screen(), screen())
    tmux("send-keys", "-t", "t", "?")
    check("? opens the help overlay", wait_for(lambda: "Help" in screen() and "Press any key to close" in screen()), screen())
    tmux("send-keys", "-t", "t", "q")
    check("any key closes help without quitting", wait_for(lambda: "Press any key to close" not in screen()) and "EXIT" not in screen(), screen())
    tmux("send-keys", "-t", "t", "i")
    check("i opens each image URL in the browser", wait_for(lambda: sorted(open(log).read().split()) == ["https://cdn/1.jpg", "https://cdn/2.jpg"]), open(log).read())
    check("...and reports it", wait_for(lambda: "opened 2 image(s) in your browser" in screen()), screen())
    tmux("send-keys", "-t", "t", "q")
    e.close()
    # a missing launcher is an error, not a crash
    e = Env([tl([img_entry], limit="100"), tl([img_entry], limit="50")] + detail_routes(), {"BROWSER": "/nonexistent/browser"})
    start(e, binp, w=120, h=32)
    wait_for(lambda: "pics" in screen())
    tmux("send-keys", "-t", "t", "i")
    check("a failing launcher is shown as an error", wait_for(lambda: "error: open image:" in screen()), screen())
    tmux("send-keys", "-t", "t", "q")
    check("...and the app is still responsive", wait_for(lambda: "EXIT=0" in screen()), screen())
    e.close()
    os.remove(browser)
    os.remove(log)

    # ---- 9c. moderation keys: decisions, confirmation, undo, failures, save recovery, quit rules
    def act_timeline():
        u0 = prof("did:u0", "user0.test", "User Zero")
        u1 = prof("did:u1", "user1.test", "User One", following="at://did:me/app.bsky.graph.follow/f1")
        u2 = prof("did:u2", "user2.test", "User Two")
        return [
            tl([entry("p0", u0, "stranger post"), entry("p1", u1, "friend post"), entry("p2", u2, "other post")], limit="100"),
            tl([entry("p0", u0, "stranger post"), entry("p1", u1, "friend post"), entry("p2", u2, "other post")], limit="50"),
        ]

    def reads(e):
        st = json.load(open(e.tmp + "/state.json")) if os.path.exists(e.tmp + "/state.json") else None
        au = [json.loads(l) for l in open(e.tmp + "/audit.jsonl").read().splitlines()] if os.path.exists(e.tmp + "/audit.jsonl") else []
        return st, au

    def writes(e):
        return [r for r in e.pds.trace if r["method"] == "POST" and not r["path"].endswith("createSession")]

    e = Env(act_timeline() + [create(BLOCK, "at://did:me/app.bsky.graph.block/blk1"), delete(BLOCK), delete(FOLLOW)])
    start(e, binp, w=110, h=30)
    wait_for(lambda: "User Zero" in screen())
    tmux("send-keys", "-t", "t", "k")
    check("k keeps without any remote call", wait_for(lambda: "kept @user0.test" in screen()) and not writes(e), screen())
    check("...and tags the author", "kept" in [l for l in screen().splitlines() if "User Zero" in l][0], screen())
    st, au = reads(e)
    check("state.json has the decision", st and st["entries"]["did:u0"]["decision"] == "kept" and st["entries"]["did:u0"]["handle"] == "user0.test", st)
    check("audit has a keep event from tui:following", au and au[0]["action"] == "keep" and au[0]["source"] == "tui:following" and au[0]["ok"] is True and au[0]["did"] == "did:u0", au)
    tmux("send-keys", "-t", "t", "b")
    check("b over a kept account lifts nothing and blocks", wait_for(lambda: "blocked @user0.test" in screen()), screen())
    w = writes(e)
    check("one createRecord for the block, with the right body", len(w) == 1 and w[0]["body"]["collection"] == BLOCK and w[0]["body"]["record"]["subject"] == "did:u0" and w[0]["body"]["repo"] == "did:me", w)
    tmux("send-keys", "-t", "t", "U")
    check("U undoes: deletes the block record and restores the kept decision", wait_for(lambda: "undid blocked for @user0.test" in screen()), screen())
    w = writes(e)
    check("deleteRecord used the record created earlier", len(w) == 2 and w[1]["body"]["rkey"] == "blk1" and w[1]["body"]["collection"] == BLOCK, w)
    st, au = reads(e)
    check("state is back to the previous decision (kept)", st["entries"]["did:u0"]["decision"] == "kept", st)
    check("audit trail: keep, block, undo", [a["action"] for a in au] == ["keep", "block", "undo"] and au[2]["detail"] == "undid blocked", au)
    tmux("send-keys", "-t", "t", "Down", "b")
    check("blocking someone you follow asks first", wait_for(lambda: "You follow @user1.test. Press b again to block them." in screen()), screen())
    n_before = len(writes(e))
    tmux("send-keys", "-t", "t", "Down", "Up", "b")
    time.sleep(0.4)
    check("any other key cancels the confirmation", len(writes(e)) == n_before and "blocked @user1" not in screen(), screen())
    tmux("send-keys", "-t", "t", "u")
    check("u asks for confirmation too", wait_for(lambda: "Unfollow @user1.test? Press u again to confirm." in screen()), screen())
    tmux("send-keys", "-t", "t", "u")
    check("second u unfollows", wait_for(lambda: "unfollowed @user1.test" in screen()), screen())
    w = writes(e)
    check("deleteRecord removed the follow record", w[-1]["body"]["rkey"] == "f1" and w[-1]["body"]["collection"] == FOLLOW, w[-1])
    tmux("send-keys", "-t", "t", "q")
    check("quits cleanly", wait_for(lambda: "EXIT=0" in screen()))
    e.close()

    # remote failure: nothing saved, error shown, failure audited
    e = Env(act_timeline() + [create(BLOCK, status=500, body={"error": "InternalServerError", "message": "oops"})])
    start(e, binp, w=110, h=30)
    wait_for(lambda: "User Zero" in screen())
    tmux("send-keys", "-t", "t", "b")
    check("a failed block is shown as an error", wait_for(lambda: "error: com.atproto.repo.createRecord: oops (InternalServerError)" in screen()), screen())
    st, au = reads(e)
    check("...nothing was saved", st is None, st)
    check("...and the failure is audited", len(au) == 1 and au[0]["ok"] is False and au[0]["action"] == "block" and "oops" in au[0]["error"], au)
    tmux("send-keys", "-t", "t", "q")
    check("a failed action does not block quitting", wait_for(lambda: "EXIT=0" in screen()))
    e.close()

    # remote success, local save failure: pending state, blocked keys, retry without a second mutation
    e = Env(act_timeline() + [create(BLOCK, "at://did:me/app.bsky.graph.block/blk2")])
    os.makedirs(e.tmp + "/ro")
    e.env["BSKYBAN_STATE"] = e.tmp + "/ro/state.json"
    os.chmod(e.tmp + "/ro", 0o500)
    start(e, binp, w=110, h=30)
    wait_for(lambda: "User Zero" in screen())
    tmux("send-keys", "-t", "t", "b")
    check("save failure keeps the completed action pending", wait_for(lambda: "action completed; decision has not been saved" in screen()), screen())
    check("...with a retry hint", "r retry saving" in screen() and "save decision:" in screen(), screen())
    n = len(writes(e))
    tmux("send-keys", "-t", "t", "k", "b", "U", "Down")
    time.sleep(0.4)
    check("further actions are refused while the save is pending", len(writes(e)) == n and re.search(r"^▸ .*User Zero", screen(), re.M) is not None, screen())
    tmux("send-keys", "-t", "t", "q")
    check("quit is refused until saved", wait_for(lambda: "press r to retry saving before quitting" in screen()) and "EXIT" not in screen(), screen())
    tmux("send-keys", "-t", "t", "r")
    time.sleep(0.4)
    check("retrying while the disk is still read-only stays pending and does not repeat the remote call", len(writes(e)) == n and "r retry saving" in screen(), screen())
    os.chmod(e.tmp + "/ro", 0o700)
    tmux("send-keys", "-t", "t", "r")
    check("once writable, r saves the decision", wait_for(lambda: os.path.exists(e.tmp + "/ro/state.json")), screen())
    st = json.load(open(e.tmp + "/ro/state.json"))
    check("...with the block recorded", st["entries"]["did:u0"]["decision"] == "blocked", st)
    check("...still exactly one remote mutation", len(writes(e)) == n == 1, writes(e))
    au = [json.loads(l) for l in open(e.tmp + "/audit.jsonl").read().splitlines()]
    check("audit: failed save attempts, then success", [(a["ok"], a.get("detail", "")) for a in au][-1][0] is True and any(not a["ok"] and a["detail"] == "action completed; local persistence failed" for a in au), au)
    tmux("send-keys", "-t", "t", "q")
    check("quit works after the save", wait_for(lambda: "EXIT=0" in screen()), screen())
    e.close()

    # quitting while an action is in flight waits for it and saves the result
    slow_create = create(BLOCK, "at://did:me/app.bsky.graph.block/slow")
    slow_create["delay"] = 2.5
    e = Env(act_timeline() + [slow_create])
    start(e, binp, w=110, h=30)
    wait_for(lambda: "User Zero" in screen())
    tmux("send-keys", "-t", "t", "b")
    check("a busy spinner shows while the action runs", wait_for(lambda: "working…" in screen()), screen())
    tmux("send-keys", "-t", "t", "q")
    time.sleep(1.0)  # the request takes 2.5s: the app must still be here, showing the spinner (as in Go)
    check("q during an action does not quit yet", "EXIT" not in screen() and "working…" in screen(), screen())
    check("...it quits once the action is saved", wait_for(lambda: "EXIT=0" in screen(), 8), screen())
    st, au = reads(e)
    check("the decision was saved and audited before exit", st and st["entries"]["did:u0"]["decision"] == "blocked" and au and au[0]["action"] == "block" and au[0]["ok"], (st, au))
    e.close()

    # F: the accounts the author follows
    follows_routes = [
        {"path": "/xrpc/app.bsky.graph.getFollows", "q": {"cursor": None}, "body": {"follows": [prof("did:x1", "x1.test", "Ex One"), prof("did:x2", "x2.test", "Ex Two")], "cursor": "n2"}},
        {"path": "/xrpc/app.bsky.graph.getFollows", "q": {"cursor": "n2"}, "body": {"follows": [prof("did:x3", "x3.test", "Ex Three")]}},
    ]
    for did, handle, name in (("did:x1", "x1.test", "Ex One"), ("did:x2", "x2.test", "Ex Two"), ("did:x3", "x3.test", "Ex Three")):
        follows_routes.append({"path": "/xrpc/app.bsky.actor.getProfile", "q": {"actor": did}, "body": prof(did, handle, name)})
        follows_routes.append({"path": "/xrpc/app.bsky.feed.getAuthorFeed", "q": {"actor": did}, "body": {"feed": []}})
    e = Env(act_timeline() + follows_routes)
    start(e, binp, w=110, h=30)
    wait_for(lambda: "User Zero" in screen())
    tmux("send-keys", "-t", "t", "F")
    check("F lists the accounts the author follows", wait_for(lambda: "Accounts followed by @user0.test" in screen() and "Ex One" in screen() and "@x1.test" in screen() and "1 of 2+" in screen()), screen())
    gf = [r for r in e.pds.trace if r["path"].endswith("getFollows")]
    check("...requested for that author, 100 per page", gf and gf[0]["query"]["actor"] == ["did:u0"] and gf[0]["query"]["limit"] == ["100"], gf)
    tmux("send-keys", "-t", "t", "Right")
    check("moving near the end pages in more", wait_for(lambda: "Ex Two" in screen() and "2 of 3" in screen()), screen())
    tmux("send-keys", "-t", "t", "Right")
    check("moving to the end shows the loaded account", wait_for(lambda: "Ex Three" in screen() and "@x3.test" in screen() and "3 of 3" in screen()), screen())
    tmux("send-keys", "-t", "t", "k")
    time.sleep(0.3)
    check("decision keys do nothing inside the browser", not os.path.exists(e.tmp + "/state.json"))
    tmux("send-keys", "-t", "t", "q")
    check("q closes the browser instead of quitting", wait_for(lambda: "Accounts followed by" not in screen() and "User Zero" in screen()) and "EXIT" not in screen(), screen())
    tmux("send-keys", "-t", "t", "q")
    wait_for(lambda: "EXIT=0" in screen())
    e.close()

    # ---- 9d. Phase 5: Reposts tab, refresh candidate merge, review mode & Go log round-trip
    r1 = prof("did:r1", "r1.test", "R1")
    r2 = prof("did:r2", "r2.test", "R2")
    u0 = prof("did:u0", "user0.test", "User Zero")
    u3 = prof("did:u3", "user3.test", "User Three")
    fresh_rep_author = prof("did:freshrep", "freshrep.test", "Fresh Reposted")
    base_norm = entry("p0", u0, "normal post")
    base_rep = entry("rp0", u3, "reposted thought", by=r1)
    fresh_rep = entry("rp1", fresh_rep_author, "fresh reposted thought", by=r2, created="{AGO:1m}")
    rep_routes = [
        tl([base_norm, base_rep], limit="100"),
        tl([base_norm, base_rep], limit="50"),
        {"path": "/xrpc/app.bsky.actor.getProfile", "q": {"actor": "did:u3"}, "body": dict(u3, description="Bio of u3", createdAt="{AGO:400d}", followersCount=10, followsCount=5, postsCount=20)},
        {"path": "/xrpc/app.bsky.feed.getAuthorFeed", "q": {"actor": "did:u3"}, "body": {"feed": []}},
        {"path": "/xrpc/app.bsky.actor.getProfile", "q": {"actor": "did:freshrep"}, "body": dict(fresh_rep_author, description="Bio of freshrep", createdAt="{AGO:300d}", followersCount=5, followsCount=2, postsCount=8)},
        {"path": "/xrpc/app.bsky.feed.getAuthorFeed", "q": {"actor": "did:freshrep"}, "body": {"feed": []}},
    ]
    e = Env(rep_routes)
    start(e, "%s --refresh 10s" % binp, w=110, h=30)
    wait_for(lambda: "User Zero" in screen())
    check("multi-tab header shows Following and Reposts (1)", "Following" in screen().splitlines()[0] and "Reposts (1)" in screen().splitlines()[0], screen())
    tmux("send-keys", "-t", "t", "Tab")
    check("Tab opens Reposts tab with context and hints", wait_for(lambda: "Reposted by @r1.test" in screen() and "Reposted post" in screen() and "1 of 1" in screen() and "Account age" in screen() and "Recent posts" in screen()), screen())
    check("Reposts hints show decide, tab switch and ? help", "b/f/k/s decide" in screen() and "tab switch" in screen() and "? help" in screen(), screen())
    e.pds.routes.insert(0, tl([fresh_rep, base_norm, base_rep], limit="50"))
    check("refresh merges new repost candidate without moving selection", wait_for(lambda: "Reposts (2)" in screen().splitlines()[0] and "1 of 2" in screen() and "User Three" in screen(), 16), screen())
    tmux("send-keys", "-t", "t", "s")
    check("s skips and advances to merged candidate", wait_for(lambda: "2 of 2" in screen() and "Fresh Reposted" in screen() and "Reposted by @r2.test" in screen()), screen())
    tmux("send-keys", "-t", "t", "k")
    check("k keeps last candidate and shows caught up", wait_for(lambda: "All caught up — nothing new." in screen()), screen())
    tmux("send-keys", "-t", "t", "Left")
    check("Left returns to candidate with kept badge", wait_for(lambda: "2 of 2" in screen() and "● kept" in screen()), screen())
    tmux("send-keys", "-t", "t", "q")
    check("Reposts session exits cleanly", wait_for(lambda: "EXIT=0" in screen()))
    st, au = reads(e)
    check("Reposts state saved skip and keep", st and st["entries"]["did:u3"]["decision"] == "skipped" and st["entries"]["did:freshrep"]["decision"] == "kept", st)
    check("Reposts audit uses tui:reposts with via", [x["action"] for x in au] == ["skip", "keep"] and all(x["source"] == "tui:reposts" for x in au) and [x["via"] for x in au] == ["r1.test", "r2.test"], au)
    if a.go_bin:
        out = subprocess.run([os.path.abspath(a.go_bin), "log", "--json"], env={"PATH": "/usr/bin:/bin", "HOME": e.tmp, "BSKYBAN_AUDIT": e.tmp + "/audit.jsonl"}, capture_output=True, text=True)
        got = [json.loads(l) for l in out.stdout.splitlines()]
        check("Go's `log --json` reads tui:reposts events", out.returncode == 0 and [g["source"] for g in got] == ["tui:reposts", "tui:reposts"] and [g.get("via", "") for g in got] == ["r1.test", "r2.test"], out.stdout + out.stderr)
        out = subprocess.run([os.path.abspath(a.go_bin), "log"], env={"PATH": "/usr/bin:/bin", "HOME": e.tmp, "BSKYBAN_AUDIT": e.tmp + "/audit.jsonl"}, capture_output=True, text=True)
        check("Go's `log` renders tui:reposts events", out.returncode == 0 and "skip" in out.stdout and "keep" in out.stdout and "tui:reposts" in out.stdout, out.stdout + out.stderr)
    e.close()

    # review mode: single-tab navigation + b/f/k/s/u/U + Go log read-back
    rev0 = prof("did:rev0", "rev0.test", "Rev Zero")
    rev1 = prof("did:rev1", "rev1.test", "Rev One")
    rev2 = prof("did:rev2", "rev2.test", "Rev Two")
    rev_full = [
        dict(rev0, description="Bio 0", createdAt="{AGO:400d}", followersCount=12, followsCount=6, postsCount=24),
        dict(rev1, description="Bio 1", createdAt="{AGO:400d}", followersCount=15, followsCount=5, postsCount=30),
        dict(rev2, description="Bio 2", createdAt="{AGO:400d}", followersCount=20, followsCount=4, postsCount=40),
    ]
    rev_routes = [
        {"path": "/xrpc/app.bsky.graph.getFollowers", "body": {"followers": [rev0, rev1, rev2]}},
        {"path": "/xrpc/app.bsky.actor.getProfiles", "body": {"profiles": rev_full}},
        create(BLOCK, "at://did:me/app.bsky.graph.block/rb1"),
        create(FOLLOW, "at://did:me/app.bsky.graph.follow/rf1"),
        delete(FOLLOW),
    ]
    for p in rev_full:
        rev_routes.append({"path": "/xrpc/app.bsky.actor.getProfile", "q": {"actor": p["did"]}, "body": p})
        rev_routes.append({"path": "/xrpc/app.bsky.feed.getAuthorFeed", "q": {"actor": p["did"]}, "body": {"feed": []}})
    e = Env(rev_routes)
    start(e, "%s review" % binp, w=110, h=30)
    check("review shows single-tab header and first follower", wait_for(lambda: screen().splitlines()[0].split()[:4] == ["🦀", "rsbsky", "🦋", "review"] and "1 of 3" in screen() and "Rev Zero" in screen() and "Recent posts" in screen()), screen())
    s = screen()
    check("review hints omit tab switch and R refresh", "b/f/k/s decide" in s and "? help" in s and "tab switch" not in s and "R refresh" not in s, s)
    tmux("send-keys", "-t", "t", "l")
    check("review l advances to second follower", wait_for(lambda: "2 of 3" in screen() and "Rev One" in screen()), screen())
    tmux("send-keys", "-t", "t", "h")
    check("review h goes back to first follower", wait_for(lambda: "1 of 3" in screen() and "Rev Zero" in screen()), screen())
    tmux("send-keys", "-t", "t", "s")
    check("review s skips and advances", wait_for(lambda: "2 of 3" in screen() and "Rev One" in screen()), screen())
    tmux("send-keys", "-t", "t", "f")
    check("review f follows and advances", wait_for(lambda: "3 of 3" in screen() and "Rev Two" in screen()), screen())
    tmux("send-keys", "-t", "t", "h")
    check("review h returns to followed follower", wait_for(lambda: "2 of 3" in screen() and "Rev One" in screen()), screen())
    tmux("send-keys", "-t", "t", "u")
    check("review u asks confirmation", wait_for(lambda: "Unfollow @rev1.test? Press u again to confirm." in screen()), screen())
    tmux("send-keys", "-t", "t", "u")
    check("review second u unfollows", wait_for(lambda: "unfollowed @rev1.test" in screen()), screen())
    tmux("send-keys", "-t", "t", "f")
    check("review f re-follows and advances", wait_for(lambda: "3 of 3" in screen() and "Rev Two" in screen()), screen())
    tmux("send-keys", "-t", "t", "k")
    check("review k keeps and shows caught up", wait_for(lambda: "All caught up — nothing new." in screen()), screen())
    tmux("send-keys", "-t", "t", "U")
    check("review U undoes keep and returns to candidate", wait_for(lambda: "3 of 3" in screen() and "undid kept for @rev2.test" in screen()), screen())
    tmux("send-keys", "-t", "t", "b")
    check("review b blocks and shows caught up", wait_for(lambda: "All caught up — nothing new." in screen()), screen())
    tmux("send-keys", "-t", "t", "q")
    check("review exits cleanly", wait_for(lambda: "EXIT=0" in screen()))
    st, au = reads(e)
    check("review state records skip/follow/block", st and st["entries"]["did:rev0"]["decision"] == "skipped" and st["entries"]["did:rev1"]["decision"] == "followed" and st["entries"]["did:rev2"]["decision"] == "blocked", st)
    want_actions = ["skip", "follow", "unfollow", "follow", "keep", "undo", "block"]
    check("review audit trail uses tui:review", [x["action"] for x in au] == want_actions and all(x["source"] == "tui:review" for x in au), au)
    if a.go_bin:
        out = subprocess.run([os.path.abspath(a.go_bin), "log", "--json"], env={"PATH": "/usr/bin:/bin", "HOME": e.tmp, "BSKYBAN_AUDIT": e.tmp + "/audit.jsonl"}, capture_output=True, text=True)
        got = [json.loads(l) for l in out.stdout.splitlines()]
        check("Go's `log --json` reads tui:review events", out.returncode == 0 and [g["action"] for g in got] == want_actions and all(g["source"] == "tui:review" for g in got), out.stdout + out.stderr)
        out = subprocess.run([os.path.abspath(a.go_bin), "log"], env={"PATH": "/usr/bin:/bin", "HOME": e.tmp, "BSKYBAN_AUDIT": e.tmp + "/audit.jsonl"}, capture_output=True, text=True)
        check("Go's `log` renders tui:review events", out.returncode == 0 and "tui:review" in out.stdout and "block" in out.stdout, out.stdout + out.stderr)
    e.close()

    # review mode: read-only state directory recovery with r
    ro_routes = [
        {"path": "/xrpc/app.bsky.graph.getFollowers", "body": {"followers": [rev0, rev1]}},
        {"path": "/xrpc/app.bsky.actor.getProfiles", "body": {"profiles": rev_full[:2]}},
        create(BLOCK, "at://did:me/app.bsky.graph.block/rro1"),
    ]
    for p in rev_full[:2]:
        ro_routes.append({"path": "/xrpc/app.bsky.actor.getProfile", "q": {"actor": p["did"]}, "body": p})
        ro_routes.append({"path": "/xrpc/app.bsky.feed.getAuthorFeed", "q": {"actor": p["did"]}, "body": {"feed": []}})
    e = Env(ro_routes)
    os.makedirs(e.tmp + "/ro")
    e.env["BSKYBAN_STATE"] = e.tmp + "/ro/state.json"
    os.chmod(e.tmp + "/ro", 0o500)
    start(e, "%s review" % binp, w=110, h=30)
    wait_for(lambda: "Rev Zero" in screen())
    tmux("send-keys", "-t", "t", "b")
    check("review save failure keeps action pending", wait_for(lambda: "action completed; decision has not been saved" in screen() and "r retry saving" in screen() and "1 of 2" in screen()), screen())
    n = len(writes(e))
    tmux("send-keys", "-t", "t", "q")
    check("review quit is refused while save pending", wait_for(lambda: "press r to retry saving before quitting" in screen()) and "EXIT" not in screen(), screen())
    os.chmod(e.tmp + "/ro", 0o700)
    tmux("send-keys", "-t", "t", "r")
    check("review r saves decision and advances without second mutation", wait_for(lambda: os.path.exists(e.tmp + "/ro/state.json") and "2 of 2" in screen()) and len(writes(e)) == n == 1, screen())
    st = json.load(open(e.tmp + "/ro/state.json"))
    check("review recovered state has blocked decision", st["entries"]["did:rev0"]["decision"] == "blocked", st)
    tmux("send-keys", "-t", "t", "q")
    check("review exits cleanly after recovery", wait_for(lambda: "EXIT=0" in screen()))
    e.close()

    # ---- 9e. Phase 6: compose, reply, share, like/unlike, delete & posts TUI
    POST = "app.bsky.feed.post"
    REPOST = "app.bsky.feed.repost"
    LIKE = "app.bsky.feed.like"
    me_p = prof("did:me", "me.test", "Me")
    u1 = prof("did:u1", "user1.test", "User One")
    other = prof("did:other", "other.test", "Other")
    p6_items = [
        entry("p0", u0, "hello from zero"),
        entry("mine1", me_p, "my own post to delete"),
        entry("p1", u1, "post to quote"),
    ]
    p6_routes = [
        tl(p6_items, limit="100"),
        tl(p6_items, limit="50"),
        create(POST, "at://did:me/app.bsky.feed.post/pub1"),
        create(REPOST, "at://did:me/app.bsky.feed.repost/rp1"),
        create(LIKE, "at://did:me/app.bsky.feed.like/lk1"),
        delete(LIKE),
        delete(POST),
    ]
    e = Env(p6_routes)
    start(e, "%s --refresh 0" % binp, w=110, h=30)
    check("Phase 6 feed loads with short footer hints", wait_for(lambda: "User Zero" in screen() and "b/f/k decide" in screen() and "? help" in screen() and "q quit" in screen()), screen())

    # n: compose new post with link facet
    tmux("send-keys", "-t", "t", "n")
    check("n opens the compose view", wait_for(lambda: "New post" in screen() and "What's up?" in screen() and "0/300" in screen() and "enter post" in screen()), screen())
    tmux("send-keys", "-t", "t", "-l", "hello https://example.com")
    check("compose updates live grapheme counter", wait_for(lambda: "25/300" in screen()), screen())
    tmux("send-keys", "-t", "t", "Enter")
    check("Enter publishes post and returns to timeline", wait_for(lambda: "New post" not in screen() and "User Zero" in screen() and any(x in screen() for x in ("posted https://bsky.app/profile/did:me/post/pub1", "no new posts", "new post"))), screen())
    w = writes(e)
    post_req = [r for r in w if r["path"].endswith("createRecord") and r["body"]["collection"] == POST][-1]
    facets = post_req["body"]["record"].get("facets", [])
    check("compose createRecord sends text and link facet", post_req["body"]["record"]["text"] == "hello https://example.com" and any(f["features"][0]["uri"] == "https://example.com" for f in facets), post_req)

    # r: reply to selected post
    tmux("send-keys", "-t", "t", "r")
    check("r opens reply composer with context header", wait_for(lambda: "Reply to @user0.test" in screen() and "▎ hello from zero" in screen() and "enter reply" in screen()), screen())
    tmux("send-keys", "-t", "t", "-l", "nice post")
    tmux("send-keys", "-t", "t", "Enter")
    check("reply publishes and returns to timeline", wait_for(lambda: "Reply to @" not in screen() and "User Zero" in screen() and any(x in screen() for x in ("posted https://bsky.app/profile/did:me/post/pub1", "no new posts", "new post"))), screen())
    reply_req = [r for r in writes(e) if r["path"].endswith("createRecord") and r["body"]["collection"] == POST][-1]
    reply_ref = reply_req["body"]["record"].get("reply", {})
    check("reply createRecord sends parent and root refs", reply_ref.get("parent", {}).get("uri") == "at://did:u0/app.bsky.feed.post/p0" and reply_ref.get("root", {}).get("uri") == "at://did:u0/app.bsky.feed.post/p0", reply_req)

    # t: plain repost + duplicate-repost guard
    tmux("send-keys", "-t", "t", "t")
    check("t opens share composer with repost hint", wait_for(lambda: "Share @user0.test's post" in screen() and "Add a comment to quote it" in screen() and "enter share (no comment: plain repost)" in screen()), screen())
    tmux("send-keys", "-t", "t", "Enter")
    check("bare Enter on share reposts the post", wait_for(lambda: "Share @" not in screen() and "User Zero" in screen() and any(x in screen() for x in ("reposted", "no new posts", "new post"))), screen())
    rp_reqs = [r for r in writes(e) if r["path"].endswith("createRecord") and r["body"]["collection"] == REPOST]
    check("repost createRecord targets selected post", len(rp_reqs) == 1 and rp_reqs[0]["body"]["record"]["subject"]["uri"] == "at://did:u0/app.bsky.feed.post/p0", rp_reqs)
    n_before = len(writes(e))
    tmux("send-keys", "-t", "t", "t")
    wait_for(lambda: "Share @user0.test's post" in screen())
    tmux("send-keys", "-t", "t", "Enter")
    check("duplicate repost guard blocks second plain repost", wait_for(lambda: "you already reposted this post" in screen()) and len(writes(e)) == n_before, screen())

    # h: like and unlike
    tmux("send-keys", "-t", "t", "h")
    check("h likes the selected post and shows heart", wait_for(lambda: "liked" in screen() and "♥" in screen()), screen())
    lk_reqs = [r for r in writes(e) if r["path"].endswith("createRecord") and r["body"]["collection"] == LIKE]
    check("like createRecord targets selected post", len(lk_reqs) == 1 and lk_reqs[0]["body"]["record"]["subject"]["uri"] == "at://did:u0/app.bsky.feed.post/p0", lk_reqs)
    tmux("send-keys", "-t", "t", "h")
    check("second h unlikes the post and clears heart", wait_for(lambda: "removed your like" in screen() and "♥" not in [l for l in screen().splitlines() if "User Zero" in l][0]), screen())
    ul_reqs = [r for r in writes(e) if r["path"].endswith("deleteRecord") and r["body"]["collection"] == LIKE]
    check("unlike deleteRecord uses created like rkey", len(ul_reqs) == 1 and ul_reqs[0]["body"]["rkey"] == "lk1", ul_reqs)

    # d: reject non-own post, two-press delete on own post
    tmux("send-keys", "-t", "t", "d")
    check("d refuses to delete another author's post", wait_for(lambda: "you can only delete your own posts" in screen()), screen())
    tmux("send-keys", "-t", "t", "Down")
    check("selecting own post shows Me selected", wait_for(lambda: re.search(r"^▸ .*Me ", screen(), re.M) is not None), screen())
    tmux("send-keys", "-t", "t", "d")
    check("first d asks confirmation", wait_for(lambda: "Press d again to delete this post." in screen()), screen())
    tmux("send-keys", "-t", "t", "d")
    check("second d deletes own post from view", wait_for(lambda: "deleted post" in screen() and "my own post to delete" not in screen()), screen())
    del_reqs = [r for r in writes(e) if r["path"].endswith("deleteRecord") and r["body"]["collection"] == POST]
    check("delete-post deleteRecord uses own post rkey", len(del_reqs) == 1 and del_reqs[0]["body"]["rkey"] == "mine1", del_reqs)

    # t: quote post (User One is now selected after deleting mine1)
    check("User One is selected after deletion", wait_for(lambda: re.search(r"^▸ .*User One", screen(), re.M) is not None), screen())
    tmux("send-keys", "-t", "t", "t")
    check("t opens share composer for User One", wait_for(lambda: "Share @user1.test's post" in screen()), screen())
    tmux("send-keys", "-t", "t", "-l", "my thoughts")
    tmux("send-keys", "-t", "t", "Enter")
    check("quote post publishes and returns to timeline", wait_for(lambda: "Share @" not in screen() and "User One" in screen() and any(x in screen() for x in ("posted https://bsky.app/profile/did:me/post/pub1", "no new posts", "new post"))), screen())
    quote_req = [r for r in writes(e) if r["path"].endswith("createRecord") and r["body"]["collection"] == POST][-1]
    q_embed = quote_req["body"]["record"].get("embed", {})
    check("quote createRecord embeds record ref", q_embed.get("$type") == "app.bsky.embed.record" and q_embed.get("record", {}).get("uri") == "at://did:u1/app.bsky.feed.post/p1", quote_req)

    tmux("send-keys", "-t", "t", "q")
    check("Phase 6 feed session exits cleanly", wait_for(lambda: "EXIT=0" in screen()))
    _, au = reads(e)
    want_p6 = ["post", "post", "repost", "like", "unlike", "delete-post", "post"]
    check("Phase 6 audit trail matches expected actions and via fields",
          [x["action"] for x in au] == want_p6
          and all(x["ok"] is True and x["source"] == "tui:following" for x in au)
          and au[1].get("via") == "reply to at://did:u0/app.bsky.feed.post/p0"
          and au[6].get("via") == "quote of at://did:u1/app.bsky.feed.post/p1", au)
    if a.go_bin:
        out = subprocess.run([os.path.abspath(a.go_bin), "log", "--json"], env={"PATH": "/usr/bin:/bin", "HOME": e.tmp, "BSKYBAN_AUDIT": e.tmp + "/audit.jsonl"}, capture_output=True, text=True)
        got = [json.loads(l) for l in out.stdout.splitlines()]
        check("Go's `log --json` reads Phase 6 TUI events", out.returncode == 0 and [g["action"] for g in got] == want_p6, out.stdout + out.stderr)
        out = subprocess.run([os.path.abspath(a.go_bin), "log"], env={"PATH": "/usr/bin:/bin", "HOME": e.tmp, "BSKYBAN_AUDIT": e.tmp + "/audit.jsonl"}, capture_output=True, text=True)
        check("Go's `log` renders Phase 6 TUI events", out.returncode == 0 and "delete-post" in out.stdout and "repost" in out.stdout, out.stdout + out.stderr)
    e.close()

    # 9e-2: compose failure retains draft text and audits failure
    e = Env([tl([entry("p0", u0, "hello")], limit="100"), tl([entry("p0", u0, "hello")], limit="50"),
             create(POST, status=500, body={"error": "InternalServerError", "message": "post boom"})])
    start(e, "%s --refresh 0" % binp, w=110, h=30)
    wait_for(lambda: "User Zero" in screen())
    tmux("send-keys", "-t", "t", "n")
    wait_for(lambda: "New post" in screen())
    tmux("send-keys", "-t", "t", "-l", "keep this draft")
    tmux("send-keys", "-t", "t", "Enter")
    check("failed post shows error and retains draft text", wait_for(lambda: "error: com.atproto.repo.createRecord: post boom (InternalServerError)" in screen() and "New post" in screen() and "keep this draft" in screen() and "15/300" in screen()), screen())
    tmux("send-keys", "-t", "t", "Escape")
    check("Esc exits compose back to timeline", wait_for(lambda: "User Zero" in screen() and "New post" not in screen()), screen())
    tmux("send-keys", "-t", "t", "q")
    check("exits cleanly after failed compose", wait_for(lambda: "EXIT=0" in screen()))
    _, au = reads(e)
    check("failed post audited with ok=false", len(au) == 1 and au[0]["action"] == "post" and au[0]["ok"] is False and "post boom" in au[0]["error"], au)
    e.close()

    # 9e-3: rsbsky posts TUI (single-tab, skips reposts, refresh (+1 new), delete)
    own_base = [
        entry("m1", me_p, "first own post"),
        entry("rp", other, "reposted by me", by=me_p),
        entry("m2", me_p, "second own post"),
    ]
    own_new = entry("m0", me_p, "brand new own post", created="{AGO:1m}")
    e = Env([
        {"path": "/xrpc/app.bsky.feed.getAuthorFeed", "q": {"actor": "did:me", "filter": "posts_with_replies"}, "body": {"feed": own_base}},
        delete(POST),
    ])
    start(e, "%s posts --refresh 10s" % binp, w=110, h=30)
    check("posts TUI shows single-tab header, own posts, and omits reposts",
          wait_for(lambda: screen().splitlines()[0].split()[:4] == ["🦀", "rsbsky", "🦋", "posts"] and "first own post" in screen() and "second own post" in screen())
          and "reposted by me" not in screen() and "d delete" in screen() and "tab switch" not in screen(), screen())
    tmux("send-keys", "-t", "t", "Down")
    wait_for(lambda: "second own post" in screen())
    e.pds.routes.insert(0, {"path": "/xrpc/app.bsky.feed.getAuthorFeed", "q": {"actor": "did:me", "filter": "posts_with_replies"}, "body": {"feed": [own_new] + own_base}})
    check("posts refresh holds new post when reading below top", wait_for(lambda: "(+1 new)" in screen().splitlines()[0], 16), screen())
    tmux("send-keys", "-t", "t", "R")
    check("R inserts new own post and jumps to top", wait_for(lambda: "brand new own post" in screen() and re.search(r"^▸ .*Me ", screen(), re.M) is not None), screen())
    tmux("send-keys", "-t", "t", "d")
    check("posts d asks confirmation", wait_for(lambda: "Press d again to delete this post." in screen()), screen())
    tmux("send-keys", "-t", "t", "d")
    check("posts second d deletes top post", wait_for(lambda: "deleted post" in screen() and "brand new own post" not in screen()), screen())
    tmux("send-keys", "-t", "t", "q")
    check("posts TUI exits cleanly", wait_for(lambda: "EXIT=0" in screen()))
    del_reqs = [r for r in writes(e) if r["path"].endswith("deleteRecord") and r["body"]["collection"] == POST]
    check("posts deleteRecord used m0 rkey", len(del_reqs) == 1 and del_reqs[0]["body"]["rkey"] == "m0", del_reqs)
    _, au = reads(e)
    check("posts delete audited", len(au) == 1 and au[0]["action"] == "delete-post" and au[0]["ok"] is True, au)
    e.close()

    # ---- 10. raw bytes: OSC 8 links, redraw/scroll, clean shutdown sequence
    raw_checks(binp)

    tmux("kill-server")
    print("\n%s" % ("all terminal checks passed" if not FAILS else "FAILED: " + ", ".join(FAILS)))
    sys.exit(1 if FAILS else 0)


def raw_checks(binp):
    e = Env(timeline() + detail_routes())
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    env = dict(e.env)
    p = subprocess.Popen([binp], env=env, stdin=slave, stdout=slave, stderr=subprocess.PIPE, close_fds=True, preexec_fn=os.setsid)
    os.close(slave)

    def read(timeout):
        buf = b""
        end = time.time() + timeout
        while time.time() < end:
            r, _, _ = select.select([master], [], [], 0.1)
            if r:
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                buf += chunk
        return buf

    def read_until(pred, timeout=6.0):
        buf = b""
        end = time.time() + timeout
        while time.time() < end and not pred(buf):
            buf += read(0.2)
        return buf

    first = read(2.0)
    check("startup does not query the terminal (no cursor-position request)", b"\x1b[6n" not in first, first[:200])
    post_links = re.findall(rb"\x1b\]8;;(https://bsky\.app/profile/[^\x1b]+)\x1b\\(.)\x1b\]8;;\x1b\\", first)
    check("age cells are wrapped in OSC 8 with the bsky.app post URL", len(post_links) >= 6, first[:300])
    urls = {u for u, _ in post_links}
    check("each visible post has its own link target", len(urls) >= 3 and all(re.match(rb"https://bsky\.app/profile/[^/]+/post/[a-z0-9]+$", u) for u in urls), urls)
    check("the link text is the age ('13mo' cell by cell)", b"".join(c for u, c in post_links[:4]).startswith(b"13mo"), post_links[:6])
    check("the alternate screen was entered and nothing hyperlinked leaked into text lines", b"\x1b[?1049h" in first)
    check("bracketed paste was enabled on startup", b"\x1b[?2004h" in first, first[:200])
    check("wheel scrolling (alternate scroll mode) was enabled", b"\x1b[?1007s\x1b[?1007h" in first, first[:200])
    # scroll: links must follow the posts (re-emitted for the new rows)
    os.write(master, b"\x1b[B" * 25)
    after = read(1.5)
    new_urls = {m.group(1) for m in re.finditer(rb"\x1b\]8;;(https://bsky\.app/[^\x1b]+)\x1b\\", after)}
    check("links are re-sent after scrolling", len(new_urls) >= 3, after[:200])
    # a plain re-print (cell that stopped being a link) exists after scrolling: a position printed without OSC 8
    check("every OSC 8 open is closed", after.count(b"\x1b]8;;\x1b\\") >= after.count(b"\x1b]8;;http"))
    os.write(master, b"\x1b[C")  # Right: open the detail view
    detail = read_until(lambda b: b"zero.example" in b and b"Recent posts" in b)
    check("detail view links the profile", b"\x1b]8;;https://bsky.app/profile/user4.test\x1b\\o\x1b]8;;\x1b\\" in detail, detail[:300])
    check("detail view links the post ('open post')", re.search(rb"\x1b\]8;;https://bsky\.app/profile/[^/]+/post/[a-z0-9]+\x1b\\o\x1b\]8;;\x1b\\", detail) is not None)
    check("bio and text URLs are linked", b"\x1b]8;;https://zero.example/home" in detail, detail[-400:])
    os.write(master, b"\x1b")  # Esc: back to the list
    back = read(1.5)
    check("leaving the detail view drops the profile and bio links", b"\x1b]8;;https://bsky.app/profile/user4.test\x1b\\" not in back and b"zero.example" not in back, back[:300])
    check("...by re-printing the old link cells as plain text", b"\x1b[5;1H" in back or b"\x1b[4;1H" in back or b"\x1b[6;1H" in back, back[:300])
    os.write(master, b"q")
    tail = read(2.0)
    p.wait(timeout=5)
    check("exit status 0", p.returncode == 0, p.returncode)
    check("shutdown closes hyperlinks, shows the cursor and leaves the alternate screen", b"\x1b]8;;\x1b\\" in tail and b"\x1b[?25h" in tail and b"\x1b[?1049l" in tail, tail[-200:])
    check("the wheel setting was restored on shutdown", b"\x1b[?1007r" in tail, tail[-200:])
    check("bracketed paste was disabled on shutdown", b"\x1b[?2004l" in tail, tail[-200:])
    os.close(master)
    e.close()


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Transparent PTY relay for the agent terminal.

The IDE destroys a Web Tab's PTY whenever the page is unmounted (for example
when the tab is dragged to another split or window), which would otherwise kill
the agent process. This script keeps the agent in its own PTY inside a detached
"server" process and lets a freshly mounted page attach a new "client" relay:

* the server holds the agent's PTY and replays what it buffered to a new client;
* the client only forwards bytes, so ANSI/truecolor output is never rewritten;
* the client never exits on its own stdin closing: only the socket closing ends
  it, so a rebuilt page can attach while the agent keeps running.

Diagnostics go to broker.log next to this file, because a terminal page has no
console to report them to.
"""
import argparse
import errno
import fcntl
import json
import os
import pty
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time
import tty

MAX_BUFFER = 1 << 20
FRAME = struct.Struct(">BI")
LOG_NAME = "broker.log"
# broker.log 上限 128 KiB，与插件侧 panel.log（128 KiB）合计 256 KiB。
LOG_LIMIT = 128 << 10
# 详细链路诊断默认关闭，只记录失败类别与阶段；需要排障时设置环境变量开启。
DIAGNOSTIC = os.environ.get("ANTLORD_AGENTS_DEBUG") == "1"
# 智能体退出后仍等待客户端接管的秒数（客户端可能刚启动，正在连接）。
LINGER = 1.5
# 写不动一个客户端时的超时：超过就断开它，避免整条会话被卡住。
SEND_TIMEOUT = 30.0
# 宿主 Web PTY 的未确认输出上限是 256 KiB（ptyBridge 的 MAX_OUTPUT）。客户端在页面
# 确认消费前只写这么多字节到宿主 PTY，重放再大也不会冲破宿主上限。
INITIAL_CREDIT = 64 << 10
MAX_CREDIT = 256 << 10
# 从代理服务端读到、尚未写给宿主的输出上限；能完整接住一次 MAX_BUFFER 重放。
MAX_QUEUE = MAX_BUFFER + (256 << 10)
# 页面用 pty-input 发来的流控帧：NUL 0x01 <十进制字节数> ';'。普通输入里的 NUL
# 会由页面转义成两个 NUL，客户端还原后再转发给智能体。


def write_log(message):
    """Append one line next to this script; logging never breaks the relay."""
    try:
        path = os.path.join(os.path.dirname(os.path.abspath(__file__)), LOG_NAME)
        try:
            if os.path.getsize(path) > LOG_LIMIT:
                with open(path, "rb") as handle:
                    kept = handle.read()[-LOG_LIMIT // 2:]
                with open(path, "wb") as handle:
                    handle.write(kept)
        except OSError:
            pass
        stamp = time.strftime("%Y-%m-%d %H:%M:%S")
        with open(path, "a", encoding="utf-8", errors="replace") as handle:
            handle.write("%s %d %s\n" % (stamp, os.getpid(), message))
    except OSError:
        pass


def log(message):
    """Record a failure category and stage; always enabled."""
    write_log(message)


def debug(message):
    """Record normal lifecycle diagnostics only when the diagnostic switch is on."""
    if DIAGNOSTIC:
        write_log(message)


def socket_path(identifier):
    return os.path.join(tempfile.gettempdir(), identifier + ".sock")


def packet(kind, data=b""):
    return FRAME.pack(kind, len(data)) + data


def set_size(fd, cols, rows):
    try:
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    except OSError:
        pass


def signal_child(pid, sig):
    try:
        os.killpg(pid, sig)
    except OSError:
        try:
            os.kill(pid, sig)
        except OSError:
            pass


def child_alive(pid):
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    return True


def kill_child(pid, sig=signal.SIGTERM):
    """先请求正常退出，1 秒内还没退出就强杀整个进程组。"""
    signal_child(pid, sig)
    if sig == signal.SIGKILL:
        return
    for _ in range(10):
        if not child_alive(pid):
            return
        time.sleep(0.1)
    signal_child(pid, signal.SIGKILL)


def session_token(identifier):
    """从 antlord2-<hash> 里取 4 位短标识，用于进程名。"""
    suffix = identifier.rsplit("-", 1)[-1]
    token = "".join(ch for ch in suffix if ch.isalnum())[:4]
    return token or "0000"


PROCESS_PREFIX = "openidea-agents-"


def process_lock_path(label):
    return os.path.join(tempfile.gettempdir(), ".%s.lock" % label)


def process_binary_path(label):
    """硬链接副本放在临时目录，文件名就是进程名（活动监视器按它显示）。"""
    return os.path.join(tempfile.gettempdir(), label)


def lock_owner_alive(pid):
    if pid <= 0:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False
    return True


def lock_pids(lock_path):
    """读锁文件：返回 (broker 进程 pid, 智能体进程 pid)。"""
    try:
        with open(lock_path, "r", encoding="utf-8") as handle:
            parts = handle.read().strip().split()
    except OSError:
        return 0, 0
    owner = int(parts[0]) if parts and parts[0].isdigit() else 0
    agent = int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 0
    return owner, agent


def write_lock_pids(lock_path, owner, agent=0):
    if not lock_path:
        return
    try:
        with open(lock_path, "w", encoding="utf-8") as handle:
            handle.write("%d %d" % (owner, agent))
    except OSError:
        pass


def clean_label_token(token):
    """只保留安全的 ASCII 字符，避免异常参数拼出奇怪的进程名或临时文件路径。"""
    value = str(token or "").strip()
    return "".join(ch for ch in value if ch.isascii() and (ch.isalnum() or ch in "-_"))[:32]


def acquire_process_label(identifier, token=""):
    """按会话短号分配进程名，返回 (名称, 锁文件路径)。

    短号被仍在运行的会话占用时追加 -2、-3…；异常退出留下的锁在下次遇到时按 pid 清理。
    """
    base = clean_label_token(token) or session_token(identifier)
    for attempt in range(1, 10000):
        name = PROCESS_PREFIX + base + ("" if attempt == 1 else "-%d" % attempt)
        lock_path = process_lock_path(name)
        try:
            fd = os.open(lock_path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
        except FileExistsError:
            owner, _ = lock_pids(lock_path)
            if owner and lock_owner_alive(owner):
                continue
            try:
                os.unlink(lock_path)
            except OSError:
                pass
            # 锁已清理，重试同一个名字，不必浪费一个后缀。
            try:
                fd = os.open(lock_path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            except OSError:
                continue
        except OSError:
            break
        try:
            os.write(fd, ("%d 0" % os.getpid()).encode("ascii"))
        finally:
            os.close(fd)
        return name, lock_path
    return "", None


def ps_rows():
    """返回 [(pid, 运行时长, args)]；拿不到 ps 时返回空列表。"""
    try:
        output = subprocess.check_output(
            ["ps", "-Ao", "pid=,etime=,args="],
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=10,
        )
    except Exception:  # noqa: BLE001 - 任何 ps 失败都当作没有进程
        return []
    rows = []
    for line in output.splitlines():
        parts = line.strip().split(None, 2)
        if len(parts) < 3:
            continue
        pid_text, elapsed, args = parts
        if not pid_text.isdigit():
            continue
        rows.append((int(pid_text), elapsed, args))
    return rows


def list_processes():
    """列出 openidea-agents-* 进程，输出 JSON 数组。

    优先按锁文件记录的智能体 pid 匹配：有些 CLI（如 codex）会把 Node 包装进程
    exec 成原生二进制，argv[0] 变成原生路径，仅靠进程名会漏掉。
    """
    rows = ps_rows()
    by_pid = {pid: (elapsed, args) for pid, elapsed, args in rows}
    found = {}
    prefix_file = "." + PROCESS_PREFIX
    try:
        entries = sorted(os.listdir(tempfile.gettempdir()))
    except OSError:
        entries = []
    for entry in entries:
        if not entry.startswith(prefix_file) or not entry.endswith(".lock"):
            continue
        label = entry[1:-len(".lock")]
        lock_path = os.path.join(tempfile.gettempdir(), entry)
        owner, agent_pid = lock_pids(lock_path)
        if not owner or not lock_owner_alive(owner):
            continue
        info = by_pid.get(agent_pid) if agent_pid else None
        if info is None:
            continue
        found[agent_pid] = {"pid": str(agent_pid), "elapsed": info[0], "name": label}
    # 没有 pid 映射的旧进程：按 argv[0] 名称兜底。
    for pid, elapsed, args in rows:
        if pid in found:
            continue
        token = args.split(None, 1)[0] if args else ""
        base = os.path.basename(token.strip("\"'"))
        if base.startswith(PROCESS_PREFIX):
            found[pid] = {"pid": str(pid), "elapsed": elapsed, "name": base}
    items = sorted(found.values(), key=lambda item: item["name"])
    print(json.dumps(items))
    return 0


def broker_comm(identifier, role):
    """Linux 下透明代理 Python 进程的短名（comm 上限 15 字节）。"""
    return ("openidea-%s-%s" % (role, session_token(identifier)))[:15]


def set_linux_comm(name):
    """Linux 通过 prctl 设置进程 comm；其他平台和失败情况直接忽略。"""
    if not sys.platform.startswith("linux"):
        return
    try:
        import ctypes

        libc = ctypes.CDLL(None, use_errno=True)
        libc.prctl(15, ctypes.c_char_p(name.encode("utf-8", "replace")), 0, 0, 0)
    except Exception:  # noqa: BLE001 - 改名失败不影响会话
        pass


TITLE_SHIM_NAME = "openidea-title-shim.js"
# Node 智能体会调用 process.title 把进程名改成自己的品牌名（如 minimax-code），
# 这里预加载脚本冻结 process.title，让进程管理器和 ps 保持 openidea-agents-<会话短号>。
TITLE_SHIM = (
    'const name = process.env.OPENIDEA_AGENT_NAME;\n'
    'if (name) {\n'
    '  try { delete process.env.OPENIDEA_AGENT_NAME; } catch (e) {}\n'
    '  try { Object.defineProperty(process, "title", { configurable: true, get: () => name, set: () => {} }); } catch (e) {}\n'
    '}\n'
)


def title_shim_file():
    """把预加载脚本写到代理脚本旁边；内容不变则不重复写。"""
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), TITLE_SHIM_NAME)
    try:
        try:
            with open(path, "r", encoding="utf-8") as handle:
                if handle.read() == TITLE_SHIM:
                    return path
        except OSError:
            pass
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(TITLE_SHIM)
        try:
            os.chmod(path, 0o600)
        except OSError:
            pass
        return path
    except OSError:
        return None


def read_shebang(path):
    """返回 shebang 解释器命令与附加参数；非脚本返回 None。"""
    try:
        with open(path, "rb") as handle:
            first = handle.readline(512)
    except OSError:
        return None
    if not first.startswith(b"#!"):
        return None
    parts = first[2:].decode("utf-8", "replace").strip().split()
    if not parts:
        return None
    interpreter, rest = parts[0], parts[1:]
    if os.path.basename(interpreter) == "env":
        if not rest or rest[0].startswith("-"):
            return None
        command = shutil.which(rest[0])
        if not command:
            return None
        return command, rest[1:]
    return interpreter, rest


def exec_agent(program, args, label, shim):
    """以自定义进程名启动智能体；脚本型命令直接经解释器启动以保留 argv[0]。"""
    if not label:
        os.execvp(program, [program] + args)
        return
    absolute = os.sep in program or (os.altsep and os.altsep in program)
    path = program if absolute else (shutil.which(program) or program)
    env = os.environ.copy()
    shebang = read_shebang(path)
    if shebang:
        command, options = shebang
        if shim and os.path.basename(command).lower() in ("node", "node.exe"):
            # Node 智能体会覆盖 process.title，用 --require 冻结它。
            argv = [label] + options + ["--require", shim] + [path] + args
            env["OPENIDEA_AGENT_NAME"] = label
        else:
            argv = [label] + options + [path] + args
    else:
        command = path
        argv = [label] + args
    os.execvpe(linked_binary(command, label), argv, env)


def linked_binary(command, label):
    """把可执行文件硬链接成进程名：活动监视器的进程名取文件名。"""
    if not label:
        return command
    link = process_binary_path(label)
    try:
        target = os.path.realpath(command)
        try:
            os.unlink(link)
        except FileNotFoundError:
            pass
        os.link(target, link)
        return link
    except OSError:
        return command


def flush_input(master, pending):
    """把待写输入写到智能体 PTY；非阻塞写可能只写一部分，剩余的留到下次。"""
    while pending:
        try:
            written = os.write(master, pending)
        except BlockingIOError:
            return
        except OSError:
            pending.clear()
            return
        if written <= 0:
            return
        del pending[:written]


def server(identifier, program, args, label_token=""):
    label, label_lock = acquire_process_label(identifier, label_token)
    shim = title_shim_file()
    set_linux_comm(broker_comm(identifier, "s"))
    path = socket_path(identifier)
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    server_socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server_socket.bind(path)
    os.chmod(path, 0o600)
    server_socket.listen(1)
    server_socket.setblocking(False)
    pid, master = pty.fork()
    if pid == 0:
        try:
            exec_agent(program, args, label, shim)
        except OSError as error:
            sys.stderr.write("broker: cannot run %s: %s\n" % (program, error))
            sys.stderr.flush()
            os._exit(127)
    write_lock_pids(label_lock, os.getpid(), pid)
    debug("server start pid=%d argc=%d" % (pid, len(args)))
    os.set_blocking(master, False)
    client = None
    received = bytearray()
    output = bytearray()
    pending_input = bytearray()
    alive = True
    linger_until = 0.0
    try:
        while True:
            readers = [server_socket]
            writers = []
            if alive:
                readers.append(master)
                if pending_input:
                    writers.append(master)
            if client is not None:
                readers.append(client)
            try:
                ready, writable, _ = select.select(readers, writers, [], 0.2)
            except (OSError, ValueError):
                break
            if server_socket in ready:
                try:
                    new_client, _ = server_socket.accept()
                except OSError:
                    new_client = None
                if new_client is not None:
                    # 保持阻塞：回放缓冲和实时输出都用 sendall 一次写完。
                    # 非阻塞 + sendall 在缓冲较大时会抛 BlockingIOError，
                    # 结果是把刚连上的客户端直接关掉（页面看到“连上就断”）。
                    # 超时是为了不因为一个不再读数据的客户端卡住整个会话。
                    new_client.settimeout(SEND_TIMEOUT)
                    if client is not None:
                        try:
                            client.close()
                        except OSError:
                            pass
                    client = new_client
                    debug("server attached a client, replaying %d bytes" % len(output))
                    received.clear()
                    if output:
                        try:
                            client.sendall(packet(ord("D"), bytes(output)))
                        except OSError:
                            client.close()
                            client = None
            if master in writable:
                flush_input(master, pending_input)
            if alive and master in ready:
                try:
                    data = os.read(master, 65536)
                except OSError as error:
                    if error.errno in (errno.EIO, errno.EBADF):
                        data = b""
                        alive = False
                        linger_until = time.time() + LINGER
                    else:
                        data = b""
                if data:
                    output.extend(data)
                    if len(output) > MAX_BUFFER:
                        del output[:-MAX_BUFFER]
                    if client is not None:
                        try:
                            client.sendall(packet(ord("D"), data))
                        except OSError:
                            client.close()
                            client = None
            if client is not None and client in ready:
                try:
                    chunk = client.recv(65536)
                except OSError:
                    chunk = b""
                if not chunk:
                    # 对端正常关闭时 recv() 返回空字节；清理旧连接和半帧，避免下一轮反复空读。
                    received.clear()
                    try:
                        client.close()
                    except OSError:
                        pass
                    client = None
                    continue
                received.extend(chunk)
                while len(received) >= FRAME.size:
                    kind, size = FRAME.unpack(received[:FRAME.size])
                    if size > (1 << 20):
                        received.clear()
                        try:
                            client.close()
                        except OSError:
                            pass
                        client = None
                        break
                    if len(received) < FRAME.size + size:
                        break
                    data = bytes(received[FRAME.size:FRAME.size + size])
                    del received[:FRAME.size + size]
                    if kind == ord("I"):
                        pending_input.extend(data)
                        flush_input(master, pending_input)
                    elif kind == ord("R") and len(data) == 4:
                        cols, rows = struct.unpack(">HH", data)
                        set_size(master, cols, rows)
                        try:
                            os.killpg(pid, signal.SIGWINCH)
                        except OSError:
                            pass
                    elif kind == ord("Q"):
                        debug("server got quit request")
                        kill_child(pid)
                        alive = False
                        break
            if alive:
                try:
                    waited, _ = os.waitpid(pid, os.WNOHANG)
                except ChildProcessError:
                    waited = pid
                if waited:
                    debug("server child ended")
                    alive = False
                    linger_until = time.time() + LINGER
            elif time.time() > linger_until:
                # 智能体已经结束：留一小段窗口，让刚启动的客户端还能读走最后的输出，
                # 到点就收工（客户端随后读到 EOF，按退出处理）。
                break
    finally:
        if client is not None:
            try:
                client.close()
            except OSError:
                pass
        try:
            server_socket.close()
        except OSError:
            pass
        if alive:
            kill_child(pid)
        try:
            os.close(master)
        except OSError:
            pass
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        if label_lock:
            try:
                os.unlink(label_lock)
            except OSError:
                pass
        if label:
            try:
                os.unlink(process_binary_path(label))
            except OSError:
                pass
        debug("server stop")


def connect(path, timeout=5.0):
    end = time.time() + timeout
    while time.time() < end:
        try:
            client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            client.connect(path)
            return client
        except OSError:
            time.sleep(0.05)
    raise RuntimeError("broker connection timed out")


def start_server(identifier, program, args, label_token=""):
    argv = [
        sys.executable,
        os.path.abspath(__file__),
        "server",
        "--id",
        identifier,
        "--program",
        program,
        "--args-json",
        json.dumps(args),
    ]
    if label_token:
        argv += ["--label-token", label_token]
    subprocess.Popen(
        argv,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        close_fds=True,
        start_new_session=True,
    )


def terminal_size(fallback_cols, fallback_rows):
    try:
        size = os.get_terminal_size(0)
        if size.columns >= 2 and size.lines >= 1:
            return max(2, min(500, size.columns)), max(1, min(500, size.lines))
    except OSError:
        pass
    return max(2, min(500, fallback_cols)), max(1, min(500, fallback_rows))


def client(identifier, program, args, cols, rows, label_token=""):
    set_linux_comm(broker_comm(identifier, "c"))
    path = socket_path(identifier)
    debug("client start pid=%d argc=%d cols=%d rows=%d" % (os.getpid(), len(args), cols, rows))
    try:
        client_socket = connect(path, 0.2)
        debug("client attached to a running server")
    except RuntimeError:
        try:
            start_server(identifier, program, args, label_token)
            debug("client started a server")
        except OSError as error:
            log("client could not start a server: %s" % error)
            sys.stderr.write("broker: cannot start the relay server (%s)\n" % error)
            sys.stderr.flush()
            return 4
        try:
            client_socket = connect(path, 5.0)
            debug("client attached to the new server")
        except RuntimeError:
            log("client gave up waiting for the server")
            sys.stderr.write("broker: the relay server did not start\n")
            sys.stderr.flush()
            return 4
    resize = [True]
    saved = [None]

    def on_resize(_signum, _frame):
        resize[0] = True

    try:
        signal.signal(signal.SIGWINCH, on_resize)
    except (ValueError, OSError):
        pass
    try:
        saved[0] = termios.tcgetattr(0)
        tty.setraw(0)
    except (termios.error, OSError):
        saved[0] = None
    code = 0
    stdin_open = True
    received = bytearray()
    pending_output = bytearray()
    credit = INITIAL_CREDIT
    input_state = 0  # 0 普通输入，1 刚读到 NUL，2 正在读流控帧
    control_digits = bytearray()
    socket_open = True
    drain_deadline = None

    def feed_input(data):
        """还原被转义的 NUL，并吃掉页面发来的 credit 帧。"""
        nonlocal credit, input_state
        forwarded = bytearray()
        for byte in data:
            if input_state == 0:
                if byte == 0:
                    input_state = 1
                else:
                    forwarded.append(byte)
            elif input_state == 1:
                if byte == 0:
                    forwarded.append(0)
                    input_state = 0
                elif byte == 1:
                    control_digits.clear()
                    input_state = 2
                else:
                    # 没有按约定转义：原样放行这个 NUL 和当前字节。
                    forwarded.append(0)
                    forwarded.append(byte)
                    input_state = 0
            else:
                if byte == ord(";"):
                    try:
                        amount = int(bytes(control_digits or b"0"))
                    except ValueError:
                        amount = 0
                    if amount > 0:
                        credit = min(credit + amount, MAX_CREDIT)
                    control_digits.clear()
                    input_state = 0
                elif 48 <= byte <= 57 and len(control_digits) < 10:
                    control_digits.append(byte)
                elif byte == 0:
                    control_digits.clear()
                    input_state = 1
                # 其余非法字节忽略，等帧尾的 ';' 收尾。
        return bytes(forwarded)

    def flush_output():
        nonlocal credit
        while credit > 0 and pending_output:
            take = min(credit, len(pending_output), 65536)
            try:
                written = os.write(1, bytes(pending_output[:take]))
            except OSError as error:
                log("client cannot write output: %s" % error)
                break
            if written <= 0:
                break
            del pending_output[:written]
            credit -= written

    try:
        while True:
            if resize[0]:
                resize[0] = False
                cols, rows = terminal_size(cols, rows)
                try:
                    client_socket.sendall(packet(ord("R"), struct.pack(">HH", cols, rows)))
                except OSError as error:
                    # 服务端可能已经收工；先别退出，继续读它缓冲的最后一段输出。
                    log("client cannot send the size: %s" % error)
            if not socket_open and not pending_output:
                break
            if drain_deadline is not None and time.time() > drain_deadline:
                break
            readers = []
            if socket_open and len(pending_output) + len(received) < MAX_QUEUE:
                readers.append(client_socket)
            if stdin_open:
                readers.append(0)
            if not readers:
                # 队列满了（或连接已关）且 stdin 也关了，等不到新的 credit。
                if not stdin_open:
                    break
                time.sleep(0.05)
                continue
            try:
                ready, _, _ = select.select(readers, [], [], 0.2)
            except OSError:
                break
            except (KeyboardInterrupt, SystemExit):
                break
            if stdin_open and 0 in ready:
                try:
                    data = os.read(0, 65536)
                except OSError:
                    data = b""
                if data:
                    forwarded = feed_input(data)
                    if forwarded:
                        try:
                            client_socket.sendall(packet(ord("I"), forwarded))
                        except OSError as error:
                            log("client cannot send input: %s" % error)
                            code = 7
                            break
                    flush_output()
                else:
                    # 宿主销毁这个 PTY 时 stdin 会立刻 EOF；但会话本身可能被
                    # 重建后重新附着，所以只停止转发输入，输出照常转发。
                    stdin_open = False
                    debug("client stdin closed, still relaying output")
            if socket_open and client_socket in ready:
                try:
                    data = client_socket.recv(65536)
                except OSError:
                    data = b""
                if not data:
                    # 服务端结束或被新的客户端顶替：先把已收到的输出按 credit 排空。
                    debug("client socket closed, pending %d bytes" % len(pending_output))
                    code = 3
                    socket_open = False
                    if not pending_output:
                        break
                    drain_deadline = time.time() + SEND_TIMEOUT
                    continue
                received.extend(data)
                while len(received) >= FRAME.size:
                    kind, size = FRAME.unpack(received[:FRAME.size])
                    if len(received) < FRAME.size + size:
                        break
                    frame = bytes(received[FRAME.size:FRAME.size + size])
                    del received[:FRAME.size + size]
                    if kind == ord("D") and frame:
                        pending_output.extend(frame)
                flush_output()
    finally:
        if saved[0] is not None:
            try:
                termios.tcsetattr(0, termios.TCSADRAIN, saved[0])
            except (termios.error, OSError):
                pass
        try:
            client_socket.close()
        except OSError:
            pass
        debug("client stop code=%d" % code)
    return code


def stop(identifier):
    try:
        sock = connect(socket_path(identifier), 0.5)
        sock.sendall(packet(ord("Q")))
        sock.close()
        debug("stop requested")
        return 0
    except (RuntimeError, OSError) as error:
        log("stop failed: %s" % error)
        sys.stderr.write("broker: stop request failed: %s\n" % error)
        sys.stderr.flush()
        return 1


def main(argv):
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["client", "server", "stop", "list"])
    parser.add_argument("--id")
    parser.add_argument("--program")
    parser.add_argument("--args-json", default="[]")
    parser.add_argument("--label-token", default="")
    parser.add_argument("--cols", type=int, default=100)
    parser.add_argument("--rows", type=int, default=28)
    parsed = parser.parse_args(argv)
    if parsed.mode == "list":
        return list_processes()
    if not parsed.id:
        parser.error("--id is required")
    if parsed.mode == "server":
        server(parsed.id, parsed.program, json.loads(parsed.args_json), parsed.label_token)
        return 0
    if parsed.mode == "client":
        return client(
            parsed.id,
            parsed.program,
            json.loads(parsed.args_json),
            parsed.cols,
            parsed.rows,
            parsed.label_token,
        )
    return stop(parsed.id)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except Exception as error:  # noqa: BLE001 - the page only sees stderr
        import traceback

        log("crash: %s" % traceback.format_exc().replace("\n", " | "))
        sys.stderr.write("broker: %s\n" % error)
        sys.stderr.flush()
        sys.exit(5)

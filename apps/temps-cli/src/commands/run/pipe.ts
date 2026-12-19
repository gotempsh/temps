// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Piped mode's wire format: real pipes for the agent, carried over the
 * sandbox terminal.
 *
 * The terminal endpoint gives a program one PTY, which merges stdout and
 * stderr and cannot signal end-of-input. A launcher reading
 * `--output-format stream-json` needs stdout alone, and a program reading a
 * finite stdin needs EOF. So in piped mode a small helper ({@link PIPE_HELPER})
 * runs inside the sandbox, starts the agent on three pipes, and frames
 * everything it relays over the (raw-mode) PTY:
 *
 *     client → sandbox:  type (1 byte) | length (u32 BE) | payload
 *     sandbox → client:  type (1 byte) | sequence (u32 BE) | length (u32 BE) | payload
 *
 * Client → sandbox: `D` stdin bytes, `E` close the agent's stdin.
 * Sandbox → client: `O` stdout bytes, `R` stderr bytes, `X` exit status
 * (decimal text; 128+N for a signal).
 *
 * Sandbox → client frames are numbered from 0. The terminal agent drops
 * output for a connection that falls far enough behind, and a dropped chunk
 * would otherwise become corrupt JSON or garbled frames on the agent's
 * stdout; with numbers the client sees the gap and fails instead.
 *
 * The sandbox → client stream is byte-stuffed so it never contains `0xFE`
 * (`0xFD` → `FD 01`, `0xFE` → `FD 02`): terminal agents in images built
 * before the fix treat an output chunk starting with `0xFE` as the
 * program's exit, and the PTY splits chunks wherever it likes.
 *
 * It is Perl because `perl-base` is part of every Debian and Ubuntu install
 * (the sandbox images' bases), so it works in existing sandboxes without an
 * image change.
 */

/** Where the helper is written in the sandbox (under the sandbox user's home, so it owns it). */
export const PIPE_HELPER_PATH = '/home/temps/.cache/temps-run/pipe-v2.pl'

/** One run's own copy of the helper (see `runAction`), next to the shared default. */
export function pipeHelperFile(invocation: string): string {
  return `/home/temps/.cache/temps-run/pipe-v2-${invocation}.pl`
}

/**
 * Largest payload in one client frame. The terminal endpoint caps a
 * WebSocket message at 64 KiB, so frames (and TTY-mode writes) stay well
 * below it.
 */
export const MAX_FRAME_PAYLOAD = 32 * 1024

export const FRAME_STDIN = 0x44 // 'D'
export const FRAME_STDIN_EOF = 0x45 // 'E'
export const FRAME_STDOUT = 0x4f // 'O'
export const FRAME_STDERR = 0x52 // 'R'
export const FRAME_EXIT = 0x58 // 'X'

/** Largest frame the client accepts from the sandbox (the helper sends at most 64 KiB). */
const MAX_INBOUND_PAYLOAD = 1024 * 1024
const OUTPUT_HEADER = 9
const OUTPUT_TYPES = new Set([FRAME_STDOUT, FRAME_STDERR, FRAME_EXIT])

/** A sandbox → client frame as the helper sends it (numbered and stuffed); for tests. */
export function encodeOutputFrame(type: number, seq: number, payload: Buffer = Buffer.alloc(0)): Buffer {
  const head = Buffer.alloc(OUTPUT_HEADER)
  head[0] = type
  head.writeUInt32BE(seq, 1)
  head.writeUInt32BE(payload.length, 5)
  return stuff(Buffer.concat([head, payload]))
}

/** Output from the sandbox went missing on the way (see the module comment). */
export class OutputLostError extends Error {
  constructor(detail: string) {
    super(
      `part of the agent's output was lost on the way from the sandbox (${detail}); ` +
        'the connection fell too far behind. What was printed so far is incomplete.',
    )
    this.name = 'OutputLostError'
  }
}

/** A client → sandbox frame. */
export function encodeFrame(type: number, payload: Buffer = Buffer.alloc(0)): Buffer {
  const head = Buffer.alloc(5)
  head[0] = type
  head.writeUInt32BE(payload.length, 1)
  return Buffer.concat([head, payload])
}

/** Stdin bytes as `D` frames, none bigger than {@link MAX_FRAME_PAYLOAD}. */
export function encodeStdin(data: Buffer, max = MAX_FRAME_PAYLOAD): Buffer[] {
  const out: Buffer[] = []
  for (let i = 0; i < data.length; i += max) out.push(encodeFrame(FRAME_STDIN, data.subarray(i, i + max)))
  return out
}

/** Split bytes into pieces of at most `max` (TTY mode, no framing). */
export function splitBytes(data: Buffer, max = MAX_FRAME_PAYLOAD): Buffer[] {
  const out: Buffer[] = []
  for (let i = 0; i < data.length; i += max) out.push(data.subarray(i, i + max))
  return out
}

export interface Frame {
  type: number
  payload: Buffer
}

const ESC = 0xfd

/** Byte-stuff `data` so it contains no `0xFE` (what the helper does to its output). */
export function stuff(data: Buffer): Buffer {
  const out: number[] = []
  for (const b of data) {
    if (b === ESC) out.push(ESC, 0x01)
    else if (b === 0xfe) out.push(ESC, 0x02)
    else out.push(b)
  }
  return Buffer.from(out)
}

/** Undo {@link stuff} across arbitrarily split chunks. */
export class Unstuffer {
  private pendingEsc = false

  push(chunk: Buffer): Buffer {
    if (!this.pendingEsc && !chunk.includes(ESC)) return chunk
    const out = Buffer.alloc(chunk.length)
    let n = 0
    for (const b of chunk) {
      if (this.pendingEsc) {
        this.pendingEsc = false
        if (b === 0x01) out[n++] = ESC
        else if (b === 0x02) out[n++] = 0xfe
        else throw new Error(`the sandbox sent a malformed piped-mode escape (0xfd 0x${b.toString(16)})`)
      } else if (b === ESC) {
        this.pendingEsc = true
      } else {
        out[n++] = b
      }
    }
    return out.subarray(0, n)
  }
}

/**
 * Reassembles frames from the helper's (stuffed, numbered) output, split
 * anywhere. Throws {@link OutputLostError} at the first sign that bytes went
 * missing: a sequence number out of order, or a header that cannot be one.
 */
export class FrameDecoder {
  private buf: Buffer = Buffer.alloc(0)
  private readonly unstuff = new Unstuffer()
  private next = 0

  push(stuffed: Buffer): Frame[] {
    let chunk: Buffer
    try {
      chunk = this.unstuff.push(stuffed)
    } catch (e) {
      throw new OutputLostError((e as Error).message)
    }
    this.buf = this.buf.length === 0 ? chunk : Buffer.concat([this.buf, chunk])
    const frames: Frame[] = []
    while (this.buf.length >= OUTPUT_HEADER) {
      const type = this.buf[0] as number
      const seq = this.buf.readUInt32BE(1)
      const len = this.buf.readUInt32BE(5)
      if (!OUTPUT_TYPES.has(type) || len > MAX_INBOUND_PAYLOAD) {
        throw new OutputLostError(`a frame header did not parse after frame ${this.next - 1}`)
      }
      if (seq !== this.next) {
        throw new OutputLostError(`expected frame ${this.next}, got ${seq}`)
      }
      if (this.buf.length < OUTPUT_HEADER + len) break
      frames.push({ type, payload: this.buf.subarray(OUTPUT_HEADER, OUTPUT_HEADER + len) })
      this.buf = this.buf.subarray(OUTPUT_HEADER + len)
      this.next++
    }
    return frames
  }

  /** Bytes received but not yet a whole frame. */
  get pending(): number {
    return this.buf.length
  }
}

/**
 * The in-sandbox helper: `perl pipe-v2.pl PROGRAM [ARGS…]`.
 *
 * - The agent's stdin is fed from `D` frames through a bounded buffer (1 MiB;
 *   past that it stops reading the terminal, which pushes back on the
 *   client) and closed on `E`.
 * - stdout and stderr are relayed as `O` and `R` frames as they arrive.
 * - TERM, HUP and INT are forwarded to the agent; its status is sent as `X`
 *   and becomes the helper's own exit status.
 * - Once the agent has exited, its output is relayed until the pipes have
 *   been idle for a second, timed from the last write to the client so a
 *   slow reader never cuts it short. A stray background child that holds a
 *   pipe open but stays quiet cannot keep the session alive; one that keeps
 *   writing is cut off after 30 seconds, and the cut is reported on stderr.
 *   Time spent blocked writing to a slow client does not count toward
 *   those 30 seconds: the program's own output (at most a pipe's worth is
 *   left when it exits) always gets through, so what a cut drops comes from
 *   processes it left running, and the program's exit status is kept.
 */
const PIPE_HELPER_SOURCE = String.raw`use strict;
use warnings;
use POSIX ();
use Time::HiRes ();

my $seq = 0; # numbers every frame sent to the client

# The helper's own stderr is the terminal: anything it says goes in a frame.
$SIG{__WARN__} = sub { frame('R', "temps run: $_[0]") };
$SIG{__DIE__} = sub { frame('R', $_[0]); frame('X', '127'); POSIX::_exit(127) };
$SIG{PIPE} = 'IGNORE';
binmode STDIN;
binmode STDOUT;
my $MAX_PENDING = 1 << 20;
# Seconds of output relayed after the program exits; fixed when the helper
# is written (see pipeHelper), never read from the environment.
my $DRAIN_CAP = __DRAIN_CAP__;
my $blocked = 0; # seconds spent waiting on the client in frame()

pipe(my $cin_r, my $cin_w) or die "temps run: pipe: $!\n";
pipe(my $out_r, my $out_w) or die "temps run: pipe: $!\n";
pipe(my $err_r, my $err_w) or die "temps run: pipe: $!\n";
my $pid = fork();
die "temps run: fork: $!\n" unless defined $pid;
if ($pid == 0) {
  close $cin_w; close $out_r; close $err_r;
  POSIX::dup2(fileno($cin_r), 0);
  POSIX::dup2(fileno($out_w), 1);
  POSIX::dup2(fileno($err_w), 2);
  $SIG{PIPE} = 'DEFAULT';
  $SIG{__WARN__} = $SIG{__DIE__} = 'DEFAULT';
  { no warnings 'exec'; exec { $ARGV[0] } @ARGV }
  print STDERR "temps run: cannot run $ARGV[0]: $!\n";
  POSIX::_exit(127);
}
close $cin_r; close $out_w; close $err_w;
for my $sig (qw(TERM HUP INT)) { $SIG{$sig} = sub { kill $sig, $pid } }
$cin_w->blocking(0);

sub frame {
  my ($type, $data) = @_;
  my $f = $type . pack('N N', $seq++, length $data) . $data;
  # Never send 0xFE: see the comment at the top of pipe.ts.
  $f =~ s/\xFD/\xFD\x01/g;
  $f =~ s/\xFE/\xFD\x02/g;
  my $off = 0;
  my $t0 = Time::HiRes::time();
  while ($off < length $f) {
    my $n = syswrite(STDOUT, $f, length($f) - $off, $off);
    if (!defined $n) { next if $!{EINTR} || $!{EAGAIN}; last }
    $off += $n;
  }
  $blocked += Time::HiRes::time() - $t0;
}

my ($ibuf, $pend) = ('', '');
my ($tty_open, $in_open, $out_open, $err_open, $eof_req) = (1, 1, 1, 1, 0);
my ($status, $reaped_at, $quiet_since, $blocked_at_reap);
# Until the program has exited and its output is drained: a program that
# closes stdout and stderr early may still be reading stdin.
while ($out_open || $err_open || !defined $status) {
  my ($rin, $win) = ('', '');
  vec($rin, fileno(STDIN), 1) = 1 if $tty_open && length($pend) < $MAX_PENDING;
  vec($rin, fileno($out_r), 1) = 1 if $out_open;
  vec($rin, fileno($err_r), 1) = 1 if $err_open;
  vec($win, fileno($cin_w), 1) = 1 if $in_open && length $pend;
  my $n = select(my $rout = $rin, my $wout = $win, undef, 0.2);
  if (!defined $status && waitpid($pid, POSIX::WNOHANG()) == $pid) {
    $status = $?;
    $reaped_at = $quiet_since = Time::HiRes::time();
    $blocked_at_reap = $blocked;
  }
  if (defined $reaped_at) {
    my $now = Time::HiRes::time();
    # Leave only when nothing is waiting to be read: data still in a pipe
    # was written by the agent and must reach the client.
    last if $n <= 0 && $now - $quiet_since > 1;
    if ($now - $reaped_at - ($blocked - $blocked_at_reap) > $DRAIN_CAP && ($out_open || $err_open)) {
      frame('R', "temps run: output from processes the program left running was cut off " . $DRAIN_CAP . "s after it exited\n");
      last;
    }
  }
  next if $n <= 0;
  for my $s ([$out_r, 'O', \$out_open], [$err_r, 'R', \$err_open]) {
    my ($fh, $type, $open) = @$s;
    next unless $$open && vec($rout, fileno($fh), 1);
    my $r = sysread($fh, my $buf, 65536);
    if (!defined $r) { next if $!{EINTR} || $!{EAGAIN}; $r = 0 }
    if ($r == 0) { $$open = 0; close $fh } else { frame($type, $buf); $quiet_since = Time::HiRes::time() if defined $reaped_at }
  }
  if ($tty_open && vec($rout, fileno(STDIN), 1)) {
    my $r = sysread(STDIN, my $buf, 65536);
    if (defined $r && $r == 0) { $tty_open = 0; $eof_req = 1 }
    elsif (defined $r) {
      $ibuf .= $buf;
      while (length($ibuf) >= 5) {
        my ($type, $len) = unpack('a N', $ibuf);
        last if length($ibuf) < 5 + $len;
        my $data = substr($ibuf, 5, $len);
        substr($ibuf, 0, 5 + $len, '');
        if ($type eq 'D') { $pend .= $data if $in_open }
        elsif ($type eq 'E') { $eof_req = 1 }
      }
    }
    elsif (!$!{EINTR} && !$!{EAGAIN}) { $tty_open = 0 }
  }
  if ($in_open && length $pend && vec($wout, fileno($cin_w), 1)) {
    my $w = syswrite($cin_w, $pend);
    if (defined $w) { substr($pend, 0, $w, '') }
    elsif (!$!{EINTR} && !$!{EAGAIN}) { $pend = ''; close $cin_w; $in_open = 0 }
  }
  if ($in_open && $eof_req && !length $pend) { close $cin_w; $in_open = 0 }
}
if (!defined $status) { waitpid($pid, 0); $status = $? }
my $code = ($status & 127) ? 128 + ($status & 127) : ($status >> 8);
frame('X', "$code");
exit $code;
`

/**
 * The helper with a given cut-off (see {@link PIPE_HELPER}); only tests
 * pass anything but the default, so they need not wait 30 seconds.
 */
export function pipeHelper(drainCapSeconds = 30): string {
  if (!Number.isInteger(drainCapSeconds) || drainCapSeconds < 1) {
    throw new Error(`The pipe helper's cut-off must be a whole number of seconds, at least 1 (got ${drainCapSeconds})`)
  }
  return PIPE_HELPER_SOURCE.replace('__DRAIN_CAP__', String(drainCapSeconds))
}

/** What runs in the sandbox in piped mode. */
export const PIPE_HELPER = pipeHelper()

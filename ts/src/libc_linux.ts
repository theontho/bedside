// Linux libc entry points used through bun:ffi (glibc 2.34+: dlopen lives in libc).
import { dlopen, FFIType as T } from "bun:ffi";

export const libc = dlopen("libc.so.6", {
  statfs: { args: [T.ptr, T.ptr], returns: T.i32 },
  flock: { args: [T.i32, T.i32], returns: T.i32 },
  listen: { args: [T.i32, T.i32], returns: T.i32 },
  getsockname: { args: [T.i32, T.ptr, T.ptr], returns: T.i32 },
  getpeername: { args: [T.i32, T.ptr, T.ptr], returns: T.i32 },
  pipe2: { args: [T.ptr, T.i32], returns: T.i32 },
  poll: { args: [T.ptr, T.u64, T.i32], returns: T.i32 },
  kill: { args: [T.i32, T.i32], returns: T.i32 },
  getrlimit: { args: [T.i32, T.ptr], returns: T.i32 },
  setrlimit: { args: [T.i32, T.ptr], returns: T.i32 },
  getpwuid: { args: [T.u32], returns: T.ptr },
  getuid: { args: [], returns: T.u32 },
}).symbols;

export const dl = dlopen("libc.so.6", {
  dlopen: { args: [T.ptr, T.i32], returns: T.u64 },
  dlsym: { args: [T.u64, T.ptr], returns: T.u64 },
  dlclose: { args: [T.u64], returns: T.i32 },
  madvise: { args: [T.u64, T.u64, T.i32], returns: T.i32 },
}).symbols;

/** poll(2) one fd for input; true when readable within `ms`. */
export function pollIn(fd: number, ms: number): boolean {
  const p = new Int32Array([fd, 1]); // struct pollfd { int fd; short events; short revents; }
  return libc.poll(p, 1, ms) > 0;
}

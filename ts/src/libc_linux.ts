// Linux libc entry points used through bun:ffi (glibc).
import { dlopen, FFIType as T } from "bun:ffi";

export const libc = dlopen("libc.so.6", {
  statfs: { args: [T.ptr, T.ptr], returns: T.i32 },
  flock: { args: [T.i32, T.i32], returns: T.i32 },
  listen: { args: [T.i32, T.i32], returns: T.i32 },
  getsockname: { args: [T.i32, T.ptr, T.ptr], returns: T.i32 },
  getpeername: { args: [T.i32, T.ptr, T.ptr], returns: T.i32 },
  madvise: { args: [T.u64, T.u64, T.i32], returns: T.i32 },
}).symbols;

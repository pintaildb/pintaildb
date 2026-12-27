// The file system the module sees: files in memory, and Blobs of the page read piece by piece. It answers the calls of
// WASI preview 1 that the module imports.

const OK = 0, BADF = 8, EXIST = 20, FBIG = 22, INVAL = 28, ISDIR = 31, NOENT = 44, NOTDIR = 54, NOTEMPTY = 55,
  NOTSUP = 58, PERM = 63;
const CHARACTER_DEVICE = 2, DIRECTORY = 3, REGULAR = 4;
const ROOT = 3; // the descriptor the module finds "/" at
const ALL_RIGHTS = (1n << 30n) - 1n;

let lastInode = 1n;

class Folder {
  type = DIRECTORY;
  inode = lastInode++;
  changed = Date.now();
  entries = new Map();
  size = 0;
}

// The browser keeps a stack for the calls of this thread, and ends the module in the middle of its work when it is full.
// The module asks whether that is near by looking for a file (`stack::is_full` in pintaildb-parser). A call with many
// arguments needs its room on the stack at once, 8 bytes for each, so whether it works tells how much is left.
const ASK_STACK = '.pintaildb/stack-is-full';
// what the module gets to finish with before it asks again, or to give its error: 160 KiB
const RESERVE = new Array(20_480).fill(0);
const nothing = () => {};

function stackIsFull() {
  try {
    nothing(...RESERVE);
    return false;
  } catch {
    return true;
  }
}

/** A file in memory. */
class MemoryFile {
  type = REGULAR;
  inode = lastInode++;
  changed = Date.now();
  constructor(bytes = new Uint8Array()) {
    this.buffer = bytes;
    this.size = bytes.length;
  }
  read(at, target) {
    const part = this.buffer.subarray(at, Math.min(at + target.length, this.size));
    target.set(part);
    return part.length;
  }
  write(at, source) {
    this.resize(Math.max(this.size, at + source.length));
    this.buffer.set(source, at);
    this.changed = Date.now();
  }
  resize(size) {
    if (size > this.buffer.length) {
      const larger = new Uint8Array(Math.max(size, Math.min(this.buffer.length * 2, this.buffer.length + (64 << 20)), 4096));
      larger.set(this.buffer.subarray(0, this.size));
      this.buffer = larger;
    } else if (size < this.size) {
      // what a later write leaves out has to read as zeros
      this.buffer.fill(0, size, this.size);
    }
    this.size = size;
    this.changed = Date.now();
  }
  bytes() {
    return this.buffer.slice(0, this.size);
  }
}

/** A Blob or File of the page: only what is read of it gets into memory. Only workers can read one this way. */
class BlobFile {
  type = REGULAR;
  readOnly = true;
  inode = lastInode++;
  constructor(blob) {
    this.blob = blob;
    this.size = blob.size;
    this.changed = blob.lastModified ?? Date.now();
    this.reader = new FileReaderSync();
  }
  read(at, target) {
    const part = this.blob.slice(at, Math.min(at + target.length, this.size));
    target.set(new Uint8Array(this.reader.readAsArrayBuffer(part)));
    return part.size;
  }
  bytes() {
    return new Uint8Array(this.reader.readAsArrayBuffer(this.blob));
  }
}

const parts = (path) => {
  const kept = [];
  for (const part of path.split('/')) {
    if (part === '..') kept.pop();
    else if (part !== '' && part !== '.') kept.push(part);
  }
  return kept;
};

export class Files {
  constructor() {
    this.root = new Folder();
    this.open = new Map([[ROOT, { node: this.root, at: 0, append: false }]]);
    this.output = { 1: '', 2: '' };
    this.folder('/tmp');
    this.folder('/.pintaildb');
  }

  // What the page does with files

  folder(path) {
    let node = this.root;
    for (const part of parts(path)) {
      if (!node.entries.has(part)) node.entries.set(part, new Folder());
      node = node.entries.get(part);
      if (node.type !== DIRECTORY) throw new Error(`${path}: a file is in the way`);
    }
    return node;
  }

  /** Puts `data` (bytes, text or a Blob) at `path`, in place of what is there. */
  put(path, data) {
    const names = parts(path);
    const name = names.pop();
    if (name === undefined) throw new Error('a file needs a name');
    const folder = this.folder(names.join('/'));
    if (folder.entries.get(name)?.type === DIRECTORY) throw new Error(`${path} is a folder`);
    if (typeof data === 'string') data = new TextEncoder().encode(data);
    else if (data instanceof ArrayBuffer) data = new Uint8Array(data);
    else if (ArrayBuffer.isView(data)) data = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    else if (!(data instanceof Blob)) throw new TypeError('a file is made of bytes, a text or a Blob');
    folder.entries.set(name, data instanceof Blob ? new BlobFile(data) : new MemoryFile(data));
  }

  /** A copy of the bytes of the file at `path`. */
  get(path) {
    const node = this.find(parts(path));
    if (node?.type !== REGULAR) throw new Error(`there is no file ${path}`);
    return node.bytes();
  }

  remove(path) {
    const names = parts(path);
    const name = names.pop();
    const folder = this.find(names);
    if (folder?.entries?.get(name)?.type !== REGULAR) throw new Error(`there is no file ${path}`);
    folder.entries.delete(name);
  }

  /** The files there are, as `{name, size}`. */
  list() {
    const found = [];
    const visit = (folder, prefix) => {
      for (const [name, node] of folder.entries) {
        if (prefix === '' && name === '.pintaildb') continue;
        if (node.type === DIRECTORY) visit(node, `${prefix}${name}/`);
        else found.push({ name: prefix + name, size: node.size });
      }
    };
    visit(this.root, '');
    return found;
  }

  find(names) {
    let node = this.root;
    for (const name of names) {
      node = node.entries?.get(name);
      if (!node) return undefined;
    }
    return node;
  }

  // What the module does

  /** The functions the module imports; `memory` gives its memory, which moves when it grows. */
  imports(memory) {
    const view = () => new DataView(memory().buffer);
    const bytes = (at, length) => new Uint8Array(memory().buffer, at >>> 0, length >>> 0);
    const text = (at, length) => new TextDecoder().decode(bytes(at, length));
    const vectors = (at, count) => {
      const v = view();
      return Array.from({ length: count }, (_, i) =>
        bytes(v.getUint32((at >>> 0) + i * 8, true), v.getUint32((at >>> 0) + i * 8 + 4, true)));
    };
    const u32 = (at, value) => view().setUint32(at >>> 0, value, true);
    const u64 = (at, value) => view().setBigUint64(at >>> 0, BigInt(value), true);
    /** The folder a path is in, its name there and what has that name. */
    const locate = (fd, at, length) => {
      const base = this.open.get(fd);
      if (!base) return { error: BADF };
      if (base.node.type !== DIRECTORY) return { error: NOTDIR };
      const names = parts(text(at, length));
      if (names.length === 0) return { node: base.node };
      const name = names.pop();
      let folder = base.node;
      for (const part of names) {
        folder = folder.entries.get(part);
        if (!folder) return { error: NOENT };
        if (folder.type !== DIRECTORY) return { error: NOTDIR };
      }
      return { folder, name, node: folder.entries.get(name) };
    };
    const stat = (node, at) => {
      at >>>= 0;
      bytes(at, 64).fill(0);
      const v = view();
      const changed = BigInt(Math.floor(node.changed)) * 1_000_000n;
      v.setBigUint64(at, 1n, true);
      v.setBigUint64(at + 8, node.inode, true);
      v.setUint8(at + 16, node.type);
      v.setBigUint64(at + 24, 1n, true);
      v.setBigUint64(at + 32, BigInt(node.size), true);
      for (const time of [40, 48, 56]) v.setBigUint64(at + time, changed, true);
      return OK;
    };
    const ofFile = (work) => (fd, ...rest) => {
      const file = this.open.get(fd);
      return file ? work(file, ...rest) : BADF;
    };
    const time = (clock) =>
      clock === 0 ? BigInt(Math.round((performance.timeOrigin + performance.now()) * 1000)) * 1000n
        : BigInt(Math.round(performance.now() * 1000)) * 1000n;

    return {
      args_sizes_get: (count, size) => (u32(count, 0), u32(size, 0), OK),
      args_get: () => OK,
      environ_sizes_get: (count, size) => (u32(count, 0), u32(size, 0), OK),
      environ_get: () => OK,
      clock_time_get: (clock, _precision, out) => (u64(out, time(clock)), OK),
      random_get: (at, length) => {
        // one call gives at most 65536 bytes
        for (let done = 0; done < length; done += 65536) {
          crypto.getRandomValues(bytes(at + done, Math.min(65536, length - done)));
        }
        return OK;
      },
      sched_yield: () => OK,
      proc_exit: (code) => {
        throw new Error(`the module ended with code ${code}`);
      },
      poll_oneoff: (subscriptions, events, count, done) => {
        // only sleeping comes this way: waits for the first clock
        const v = view();
        let wait = Infinity;
        let first = 0;
        for (let i = 0; i < count; i++) {
          const at = (subscriptions >>> 0) + i * 48;
          if (v.getUint8(at + 8) !== 0) return NOTSUP;
          const absolute = v.getUint16(at + 40, true) & 1;
          let timeout = v.getBigUint64(at + 24, true);
          if (absolute) timeout -= time(v.getUint32(at + 16, true));
          if (Number(timeout) < wait) [wait, first] = [Number(timeout), i];
        }
        if (wait > 0 && wait < Infinity) {
          const until = performance.now() + wait / 1e6;
          while (performance.now() < until);
        }
        bytes(events, 32).fill(0);
        u64(events, v.getBigUint64((subscriptions >>> 0) + first * 48, true));
        u32(done, 1);
        return OK;
      },

      fd_prestat_get: (fd, out) => {
        if (fd !== ROOT) return BADF;
        u32(out, 0);
        u32(out + 4, 1);
        return OK;
      },
      fd_prestat_dir_name: (fd, at) => {
        if (fd !== ROOT) return BADF;
        bytes(at, 1)[0] = 0x2f;
        return OK;
      },
      fd_fdstat_get: (fd, at) => {
        const file = this.open.get(fd);
        if (!file && fd > 2) return BADF;
        bytes(at, 24).fill(0);
        const v = view();
        at >>>= 0;
        v.setUint8(at, file ? file.node.type : CHARACTER_DEVICE);
        v.setUint16(at + 2, file?.append ? 1 : 0, true);
        v.setBigUint64(at + 8, ALL_RIGHTS, true);
        v.setBigUint64(at + 16, ALL_RIGHTS, true);
        return OK;
      },
      fd_fdstat_set_flags: ofFile((file, flags) => {
        file.append = (flags & 1) !== 0;
        return OK;
      }),
      fd_close: (fd) => (this.open.delete(fd) ? OK : BADF),
      fd_sync: ofFile(() => OK),
      fd_filestat_get: ofFile((file, at) => stat(file.node, at)),
      fd_filestat_set_size: ofFile((file, size) => {
        if (file.node.type !== REGULAR) return INVAL;
        if (file.node.readOnly) return PERM;
        try {
          file.node.resize(Number(size));
        } catch {
          return FBIG;
        }
        return OK;
      }),
      fd_filestat_set_times: ofFile((file, _read, written, flags) => {
        if (flags & 8) file.node.changed = Date.now();
        else if (flags & 4) file.node.changed = Number(written / 1_000_000n);
        return OK;
      }),
      fd_seek: ofFile((file, offset, from, out) => {
        const base = from === 0 ? 0 : from === 1 ? file.at : file.node.size;
        const at = base + Number(offset);
        if (at < 0) return INVAL;
        file.at = at;
        u64(out, at);
        return OK;
      }),
      fd_read: (fd, at, count, out) => {
        if (fd === 0) return u32(out, 0), OK;
        const file = this.open.get(fd);
        if (!file) return BADF;
        if (file.node.type !== REGULAR) return ISDIR;
        let total = 0;
        for (const target of vectors(at, count)) {
          const read = file.node.read(file.at, target);
          file.at += read;
          total += read;
          if (read < target.length) break;
        }
        u32(out, total);
        return OK;
      },
      fd_write: (fd, at, count, out) => {
        const sources = vectors(at, count);
        const total = sources.reduce((sum, source) => sum + source.length, 0);
        const file = this.open.get(fd);
        if (fd === 1 || fd === 2) {
          // the last of what the module printed, such as the message of a panic
          for (const source of sources) this.output[fd] += new TextDecoder().decode(source);
          this.output[fd] = this.output[fd].slice(-10_000);
        } else if (!file) {
          return BADF;
        } else if (file.node.type !== REGULAR) {
          return ISDIR;
        } else if (file.node.readOnly) {
          return PERM;
        } else {
          try {
            for (const source of sources) {
              if (file.append) file.at = file.node.size;
              file.node.write(file.at, source);
              file.at += source.length;
            }
          } catch {
            return FBIG;
          }
        }
        u32(out, total);
        return OK;
      },
      fd_readdir: (fd, at, length, cookie, out) => {
        const folder = this.open.get(fd)?.node;
        if (!folder) return BADF;
        if (folder.type !== DIRECTORY) return NOTDIR;
        const entries = [['.', folder], ['..', folder], ...folder.entries];
        const target = bytes(at, length);
        let used = 0;
        for (let i = Number(cookie); i < entries.length && used < target.length; i++) {
          const [name, node] = entries[i];
          const encoded = new TextEncoder().encode(name);
          const entry = new Uint8Array(24 + encoded.length);
          const v = new DataView(entry.buffer);
          v.setBigUint64(0, BigInt(i + 1), true);
          v.setBigUint64(8, node.inode, true);
          v.setUint32(16, encoded.length, true);
          v.setUint8(20, node.type);
          entry.set(encoded, 24);
          // one that does not fit is cut, which tells the module to ask again with more room
          const part = entry.subarray(0, target.length - used);
          target.set(part, used);
          used += part.length;
        }
        u32(out, used);
        return OK;
      },

      path_open: (fd, _follow, at, length, how, _rights, _inheriting, flags, out) => {
        const found = locate(fd, at, length);
        if (found.error) return found.error;
        let node = found.node;
        const [create, folderOnly, fresh, empty] = [1, 2, 4, 8].map((bit) => (how & bit) !== 0);
        if (node && create && fresh) return EXIST;
        if (!node) {
          if (!create) return NOENT;
          node = new MemoryFile();
          found.folder.entries.set(found.name, node);
        }
        if (folderOnly && node.type !== DIRECTORY) return NOTDIR;
        if (empty && node.type === REGULAR) {
          if (node.readOnly) return PERM;
          node.resize(0);
        }
        let next = ROOT + 1;
        while (this.open.has(next)) next++;
        this.open.set(next, { node, at: 0, append: (flags & 1) !== 0 });
        u32(out, next);
        return OK;
      },
      path_filestat_get: (fd, _follow, at, length, out) => {
        if (length === ASK_STACK.length && text(at, length) === ASK_STACK) {
          return stackIsFull() ? stat(this.root, out) : NOENT;
        }
        const found = locate(fd, at, length);
        return found.error ?? (found.node ? stat(found.node, out) : NOENT);
      },
      path_create_directory: (fd, at, length) => {
        const found = locate(fd, at, length);
        if (found.error) return found.error;
        if (found.node) return EXIST;
        found.folder.entries.set(found.name, new Folder());
        return OK;
      },
      path_remove_directory: (fd, at, length) => {
        const found = locate(fd, at, length);
        if (found.error) return found.error;
        if (!found.node) return NOENT;
        if (found.node.type !== DIRECTORY) return NOTDIR;
        if (!found.folder) return PERM;
        if (found.node.entries.size > 0) return NOTEMPTY;
        found.folder.entries.delete(found.name);
        return OK;
      },
      path_unlink_file: (fd, at, length) => {
        const found = locate(fd, at, length);
        if (found.error) return found.error;
        if (!found.node) return NOENT;
        if (found.node.type === DIRECTORY) return ISDIR;
        found.folder.entries.delete(found.name);
        return OK;
      },
      path_rename: (fd, at, length, newFd, newAt, newLength) => {
        const from = locate(fd, at, length);
        const to = locate(newFd, newAt, newLength);
        if (from.error || to.error) return from.error || to.error;
        if (!from.node) return NOENT;
        if (!from.folder || !to.folder) return PERM;
        if (to.node === from.node) return OK;
        if (to.node?.type === DIRECTORY && to.node.entries.size > 0) return NOTEMPTY;
        from.folder.entries.delete(from.name);
        to.folder.entries.set(to.name, from.node);
        return OK;
      },
      // there are no links
      path_readlink: (fd, at, length) => {
        const found = locate(fd, at, length);
        return found.error ?? (found.node ? INVAL : NOENT);
      },
    };
  }
}

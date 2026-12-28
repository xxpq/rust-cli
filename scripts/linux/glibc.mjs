// 读 ELF 的版本需求（.gnu.version_r）：产物要哪些共享库的哪些符号版本（GLIBC_2.28 之类）。
// 为什么按产物算而不是按构建机算：链接器按构建机的 glibc 选符号版本，构建机新，产物的版本需求就跟着高；
// 老服务器上的 loader 遇到没装的版本只报一句 “version `GLIBC_2.30' not found”，看不出该换什么。
// 所以发版前按产物实际要的版本核对基线（scripts/npm/package/platforms.json 的 glibcMin，linux.md）。
// 纯函数：给字节，返回版本需求；不读文件、不跑命令。

const PT_LOAD = 1;
const PT_DYNAMIC = 2;
const DT_NULL = 0;
const DT_STRTAB = 5;
const DT_STRSZ = 10;
const DT_VERNEED = 0x6ffffffe;

/** 程序头：类型、文件偏移、虚拟地址与文件里的长度。 */
function programHeaders(buf) {
  const phoff = Number(buf.readBigUInt64LE(32));
  const phentsize = buf.readUInt16LE(54);
  const phnum = buf.readUInt16LE(56);
  const headers = [];
  for (let i = 0; i < phnum; i += 1) {
    const at = phoff + i * phentsize;
    headers.push({
      type: buf.readUInt32LE(at),
      offset: Number(buf.readBigUInt64LE(at + 8)),
      vaddr: Number(buf.readBigUInt64LE(at + 16)),
      filesz: Number(buf.readBigUInt64LE(at + 32)),
    });
  }
  return headers;
}

/** 动态段的标签表：d_tag → d_val。遇到 DT_NULL 停。 */
function dynamicTags(buf, dynamic) {
  const tags = new Map();
  for (let at = dynamic.offset; at + 16 <= dynamic.offset + dynamic.filesz; at += 16) {
    const tag = buf.readBigInt64LE(at);
    if (tag === 0n) break;
    tags.set(Number(tag), Number(buf.readBigUInt64LE(at + 8)));
  }
  return tags;
}

/**
 * 版本需求：共享库的名字 → 它要的符号版本。静态链接的二进制没有动态段，返回空数组。
 * 解析的是动态段里的 DT_VERNEED（指向 Elf64_Verneed 链表），版本名在动态字符串表里。
 */
export function parseVersionNeeds(buf) {
  if (buf.length < 64 || buf.toString("latin1", 0, 4) !== "\x7fELF") throw new Error("不是 ELF 文件");
  if (buf[4] !== 2) throw new Error(`不是 64 位 ELF（EI_CLASS=${buf[4]}）`);
  if (buf[5] !== 1) throw new Error(`不是 little-endian 的 ELF（EI_DATA=${buf[5]}）`);
  const headers = programHeaders(buf);
  const dynamic = headers.find((header) => header.type === PT_DYNAMIC);
  if (!dynamic) return [];
  const tags = dynamicTags(buf, dynamic);
  const strtab = tags.get(DT_STRTAB);
  const verneed = tags.get(DT_VERNEED);
  if (strtab === undefined || verneed === undefined) return [];
  const loads = headers.filter((header) => header.type === PT_LOAD);
  // 虚拟地址换文件偏移：落在哪个 PT_LOAD 里就减掉它的偏移。
  const toOffset = (vaddr) => {
    const load = loads.find((item) => vaddr >= item.vaddr && vaddr < item.vaddr + item.filesz);
    return load === undefined ? null : load.offset + (vaddr - load.vaddr);
  };
  const strtabAt = toOffset(strtab);
  const verneedAt = toOffset(verneed);
  if (strtabAt === null || verneedAt === null) return [];
  const limit = strtabAt + (tags.get(DT_STRSZ) ?? 0);
  const cstring = (offset) => {
    const at = strtabAt + offset;
    const end = buf.indexOf(0, at);
    return buf.toString("latin1", at, end < 0 || end > limit ? limit : end);
  };
  const needs = [];
  let at = verneedAt;
  for (;;) {
    const count = buf.readUInt16LE(at + 2);
    const file = cstring(buf.readUInt32LE(at + 4));
    const versions = [];
    let auxAt = at + buf.readUInt32LE(at + 8);
    for (let i = 0; i < count; i += 1) {
      versions.push(cstring(buf.readUInt32LE(auxAt + 8)));
      const next = buf.readUInt32LE(auxAt + 12);
      if (!next) break;
      auxAt += next;
    }
    needs.push({ file, versions });
    const next = buf.readUInt32LE(at + 12);
    if (!next) break;
    at += next;
  }
  return needs;
}

/** 版本需求里的 glibc 版本（"2.28" 这样的，去重，按版本从低到高）。别的库（libgcc_s 之类）不算。 */
export function glibcVersions(buf) {
  const versions = new Set();
  for (const need of parseVersionNeeds(buf)) {
    for (const version of need.versions) {
      const match = /^GLIBC_(\d+(?:\.\d+)*)$/u.exec(version);
      if (match) versions.add(match[1]);
    }
  }
  return [...versions].sort(compareVersions);
}

/** 产物要求的最高 glibc 版本（"2.28"）；静态链接或没有 glibc 依赖时 null。 */
export function requiredGlibc(buf) {
  const versions = glibcVersions(buf);
  return versions.length ? versions.at(-1) : null;
}

/** 比较两个版本号（"2.28" 与 "2.9"）：按数字分段比，所以 2.28 比 2.9 新。 */
export function compareVersions(a, b) {
  const left = String(a).split(".").map(Number);
  const right = String(b).split(".").map(Number);
  for (let i = 0; i < Math.max(left.length, right.length); i += 1) {
    const l = left[i] ?? 0;
    const r = right[i] ?? 0;
    if (l !== r) return l < r ? -1 : 1;
  }
  return 0;
}

/**
 * 产物与基线不符时的问题清单（空数组表示通过）：产物要的版本比基线新就在这里报出来。
 * 没有 glibc 依赖（静态链接）不看基线。
 */
export function glibcProblems(buf, min) {
  const required = requiredGlibc(buf);
  if (required === null) return [];
  if (compareVersions(required, min) <= 0) return [];
  return [`产物要求 glibc ${required}，超过基线 ${min}`];
}

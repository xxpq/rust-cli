// scripts/linux/glibc.mjs 的测试：ELF 的版本需求怎么读出来的、基线怎么比。
//   node --test scripts/linux/glibc.test.mjs
// ELF 用合成的字节，不依赖真实的构建产物。
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  compareVersions,
  glibcProblems,
  glibcVersions,
  parseVersionNeeds,
  requiredGlibc,
} from "./glibc.mjs";

const BASE = 0x400000;
const PHDR_SIZE = 56;

/**
 * 合成的 64 位小端 ELF：一个 PT_LOAD 装下全部内容，一个 PT_DYNAMIC 指向动态段。
 * 动态段里有 DT_STRTAB、DT_STRSZ、DT_VERNEED，版本需求按 Elf64_Verneed / Elf64_Vernaux 的真实布局排。
 */
function elfWithNeeds(libs) {
  const strings = [];
  let strSize = 0;
  const strOffset = (text) => {
    const offset = strSize;
    strSize += Buffer.byteLength(text) + 1;
    strings.push(Buffer.from(`${text}\0`, "latin1"));
    return offset;
  };
  const meta = libs.map((lib) => ({
    file: strOffset(lib.file),
    versions: lib.versions.map((version) => strOffset(version)),
  }));
  const entries = libs.map((lib, index) => {
    const size = 16 + 16 * lib.versions.length;
    const buf = Buffer.alloc(size);
    buf.writeUInt16LE(1, 0); // vn_version
    buf.writeUInt16LE(lib.versions.length, 2); // vn_cnt
    buf.writeUInt32LE(meta[index].file, 4); // vn_file
    buf.writeUInt32LE(16, 8); // vn_aux：第一个 Elf64_Vernaux 的偏移
    buf.writeUInt32LE(index === libs.length - 1 ? 0 : size, 12); // vn_next
    lib.versions.forEach((_, j) => {
      const at = 16 + j * 16;
      buf.writeUInt16LE(j + 1, at + 6); // vna_other
      buf.writeUInt32LE(meta[index].versions[j], at + 8); // vna_name
      buf.writeUInt32LE(j === lib.versions.length - 1 ? 0 : 16, at + 12); // vna_next
    });
    return buf;
  });
  const strtab = Buffer.concat(strings);
  const verneed = Buffer.concat(entries);
  const phoff = 64;
  const dataStart = phoff + 2 * PHDR_SIZE;
  const strtabAt = dataStart;
  const verneedAt = strtabAt + strtab.length;
  const dynamicAt = verneedAt + verneed.length;
  const dynamic = Buffer.alloc(64);
  const put = (index, tag, value) => {
    dynamic.writeBigInt64LE(BigInt(tag), index * 16);
    dynamic.writeBigUInt64LE(BigInt(value), index * 16 + 8);
  };
  put(0, 5, BASE + strtabAt); // DT_STRTAB
  put(1, 10, strtab.length); // DT_STRSZ
  put(2, 0x6ffffffe, BASE + verneedAt); // DT_VERNEED
  put(3, 0, 0); // DT_NULL
  const size = dynamicAt + dynamic.length;
  const buf = Buffer.alloc(size);
  buf.write("\x7fELF", 0, "latin1");
  buf[4] = 2;
  buf[5] = 1;
  buf[6] = 1;
  buf.writeUInt16LE(3, 16); // ET_DYN
  buf.writeUInt16LE(62, 18); // x86-64
  buf.writeBigUInt64LE(BigInt(phoff), 32);
  buf.writeUInt16LE(PHDR_SIZE, 54);
  buf.writeUInt16LE(2, 56);
  const phdr = (index, type, offset, vaddr, filesz) => {
    const at = phoff + index * PHDR_SIZE;
    buf.writeUInt32LE(type, at);
    buf.writeBigUInt64LE(BigInt(offset), at + 8);
    buf.writeBigUInt64LE(BigInt(vaddr), at + 16);
    buf.writeBigUInt64LE(BigInt(filesz), at + 32);
    buf.writeBigUInt64LE(BigInt(filesz), at + 40);
  };
  phdr(0, 1, 0, BASE, size); // PT_LOAD
  phdr(1, 2, dynamicAt, BASE + dynamicAt, dynamic.length); // PT_DYNAMIC
  strtab.copy(buf, strtabAt);
  verneed.copy(buf, verneedAt);
  dynamic.copy(buf, dynamicAt);
  return buf;
}

/** 静态链接的 ELF：没有动态段。 */
function staticElf() {
  const buf = Buffer.alloc(64 + PHDR_SIZE);
  buf.write("\x7fELF", 0, "latin1");
  buf[4] = 2;
  buf[5] = 1;
  buf.writeUInt16LE(2, 16);
  buf.writeUInt16LE(62, 18);
  buf.writeBigUInt64LE(64n, 32);
  buf.writeUInt16LE(PHDR_SIZE, 54);
  buf.writeUInt16LE(1, 56);
  buf.writeUInt32LE(1, 64); // PT_LOAD
  buf.writeBigUInt64LE(0n, 72);
  buf.writeBigUInt64LE(BigInt(BASE), 80);
  buf.writeBigUInt64LE(BigInt(buf.length), 96);
  buf.writeBigUInt64LE(BigInt(buf.length), 104);
  return buf;
}

test("版本需求：读出共享库与它们要的符号版本", () => {
  const bytes = elfWithNeeds([
    { file: "libgcc_s.so.1", versions: ["GCC_3.0"] },
    { file: "libc.so.6", versions: ["GLIBC_2.2.5", "GLIBC_2.28", "GLIBC_2.34"] },
  ]);
  assert.deepEqual(parseVersionNeeds(bytes), [
    { file: "libgcc_s.so.1", versions: ["GCC_3.0"] },
    { file: "libc.so.6", versions: ["GLIBC_2.2.5", "GLIBC_2.28", "GLIBC_2.34"] },
  ]);
});

test("版本需求：静态链接的二进制没有动态段，没有需求", () => {
  assert.deepEqual(parseVersionNeeds(staticElf()), []);
  assert.deepEqual(glibcVersions(staticElf()), []);
  assert.equal(requiredGlibc(staticElf()), null);
  assert.deepEqual(glibcProblems(staticElf(), "2.28"), []);
});

test("glibc 版本：只要 GLIBC_ 的，按版本从低到高排", () => {
  const bytes = elfWithNeeds([
    { file: "libm.so.6", versions: ["GLIBC_2.35"] },
    { file: "libc.so.6", versions: ["GLIBC_2.2.5", "GLIBC_2.9", "GLIBC_2.28"] },
  ]);
  assert.deepEqual(glibcVersions(bytes), ["2.2.5", "2.9", "2.28", "2.35"]);
  assert.equal(requiredGlibc(bytes), "2.35");
});

test("版本比较：按数字分段比，2.28 比 2.9 新", () => {
  assert.equal(compareVersions("2.28", "2.9"), 1);
  assert.equal(compareVersions("2.9", "2.28"), -1);
  assert.equal(compareVersions("2.28", "2.28"), 0);
  assert.equal(compareVersions("2.2.5", "2.28"), -1);
  assert.equal(compareVersions("2.34", "2.28"), 1);
});

test("基线：产物要的版本不超过基线就通过，超过就报出来", () => {
  const bytes = elfWithNeeds([{ file: "libc.so.6", versions: ["GLIBC_2.28"] }]);
  assert.deepEqual(glibcProblems(bytes, "2.28"), []);
  // 基线比产物要的还老就不行：2.17 的服务器装不了要 2.28 的二进制。
  assert.deepEqual(glibcProblems(bytes, "2.17"), ["产物要求 glibc 2.28，超过基线 2.17"]);
  const newer = elfWithNeeds([{ file: "libc.so.6", versions: ["GLIBC_2.30"] }]);
  assert.deepEqual(glibcProblems(newer, "2.28"), ["产物要求 glibc 2.30，超过基线 2.28"]);
});

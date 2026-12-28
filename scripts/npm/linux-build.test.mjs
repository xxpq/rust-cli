// scripts/npm/linux-build.mjs 的测试：基线与构建镜像的对应、容器里跑什么、docker 的参数。
//   node --test scripts/npm/linux-build.test.mjs
import assert from "node:assert/strict";
import test from "node:test";

import { containerImage, containerScript, dockerArgs, verifyArgs } from "./linux-build.mjs";
import { platforms } from "./package.mjs";

test("基线：2.28 用 AlmaLinux 8（它的 glibc 就是 2.28），别的基线要显式加镜像", () => {
  assert.equal(containerImage("2.28"), "almalinux:8");
  assert.throws(() => containerImage("2.17"), /没有 glibc 2.17 对应的构建镜像/u);
});

test("平台表里的 Linux 平台都有基线，基线都有对应的镜像", () => {
  for (const platform of platforms.filter((item) => item.os === "linux")) {
    assert.ok(platform.glibcMin, platform.id);
    assert.ok(containerImage(platform.glibcMin), platform.id);
  }
});

test("容器脚本：装 C/C++ 工具链、装 Rust、编译；要发版版本号，不让容器去加 build-number", () => {
  const script = containerScript({ target: "x86_64-unknown-linux-gnu" });
  assert.match(script, /test -n "\$ZCODE_RELEASE_VERSION"/u);
  assert.match(script, /gcc-toolset-11/u);
  assert.match(script, /libstdc\+\+\.a/u);
  assert.match(script, /sh\.rustup\.rs/u);
  assert.match(script, /cargo build --release --locked -p rust-cli --bin zcode-rs/u);
  assert.match(script, /--target x86_64-unknown-linux-gnu/u);
});

test("docker 参数：挂进工作目录，透传发版的环境变量", () => {
  const args = dockerArgs({
    image: "almalinux:8",
    script: "cargo build",
    workspace: "/w",
    env: { ZCODE_RELEASE_VERSION: "0.1.95", CARGO_TERM_COLOR: "" },
  });
  assert.deepEqual(args, [
    "run",
    "--rm",
    "-v",
    "/w:/src",
    "-w",
    "/src",
    "-e",
    "ZCODE_RELEASE_VERSION=0.1.95",
    "almalinux:8",
    "bash",
    "-lc",
    "cargo build",
  ]);
});

test("在同一个镜像里起一下产物：基线以上的 glibc 要真的能跑它", () => {
  assert.deepEqual(
    verifyArgs({
      image: "almalinux:8",
      workspace: "/w",
      relative: "target/x86_64-unknown-linux-gnu/release/zcode-rs",
    }),
    [
      "run",
      "--rm",
      "-v",
      "/w:/src",
      "-w",
      "/src",
      "almalinux:8",
      "/src/target/x86_64-unknown-linux-gnu/release/zcode-rs",
      "--version",
    ],
  );
});

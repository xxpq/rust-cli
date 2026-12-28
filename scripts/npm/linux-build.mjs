#!/usr/bin/env node
// Linux 的 gnu 产物在旧 glibc 的容器里编译（docs/specs/rust-cli/linux.md）：
//   node scripts/npm/linux-build.mjs <platform id>
// 为什么要换环境：链接器按构建机的 glibc 选符号版本。构建机是 ubuntu-22.04（glibc 2.35），
// 产物的版本需求就跟着到 2.35；老服务器（glibc 2.28 之类）的 loader 只会说
// “version `GLIBC_2.30' not found”。容器里的 glibc 就是要发布的基线，Rust 与 C 依赖
// （ring / sqlite / mimalloc / ugrep）都在里面编、链，产物的需求就压在基线内。
// 基线只有一个出处：scripts/npm/package/platforms.json 的 glibcMin；编译完按产物的实际需求再核一遍，
// 再在同一个镜像里起一下产物。
// 只在发版流水线上用（正式发版给 ZCODE_RELEASE_VERSION）：容器里是 root，产物在工作目录里归 root。
import { execFile } from "node:child_process";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { BINARY_NAME } from "../binary.mjs";
import { glibcProblems, requiredGlibc } from "../linux/glibc.mjs";
import { platforms, root } from "./package.mjs";

const execFileAsync = promisify(execFile);

/**
 * 基线 → 构建镜像：镜像里的 glibc 就是产物要的基线。改基线时在这里加一条
 * （镜像要能给 ugrep 静态链接 libstdc++：C++ 工具链得有 libstdc++.a）。
 */
export function containerImage(glibcMin) {
  const images = {
    // AlmaLinux 8 的 glibc 是 2.28（RHEL 8 / Debian 10 一代的服务器）。
    "2.28": "almalinux:8",
  };
  const image = images[glibcMin];
  if (!image) {
    throw new Error(
      `没有 glibc ${glibcMin} 对应的构建镜像：在 ${fileURLToPath(import.meta.url)} 的 containerImage 里加一条`,
    );
  }
  return image;
}

/**
 * 容器里跑的脚本：装 C/C++ 工具链（ugrep 的 C++ 运行库要静态链接进去）、装 Rust、编译。
 * Rust 用 rustup 装：官方工具链的二进制基线是 glibc 2.17，在 2.28 的镜像里能跑；
 * 版本由仓库根的 rust-toolchain.toml 定（rustup 见到没有的工具链会自己装上）。
 */
export function containerScript({ target }) {
  return [
    "set -eux",
    // 正式发版要 ZCODE_RELEASE_VERSION：没它的时候 release 编译会去加 build-number 的计数（version.md §3），
    // 容器里改的是挂进来的仓库，发出去的版本号就与 npm 包对不上了。
    'test -n "$ZCODE_RELEASE_VERSION"',
    // C/C++ 工具链用 gcc-toolset-11（gcc 11.2，与发版机 ubuntu-22.04 的 gcc 11 接近）：
    // ugrep 的 C++ 运行库要静态链接进去，所以工具链里得有 libstdc++.a（系统 gcc 8.5 没有）。
    "dnf install -y --setopt=install_weak_deps=False gcc-toolset-11 gcc-toolset-11-libstdc++-devel glibc-devel curl ca-certificates tar gzip",
    "source /opt/rh/gcc-toolset-11/enable",
    "test -f \"$(c++ -print-file-name=libstdc++.a)\"",
    "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none",
    '. "$HOME/.cargo/env"',
    // 仓库根的 rust-toolchain.toml 定版本与组件：rustup 见到没装的工具链会自己装上。
    "rustup show active-toolchain",
    "cargo --version",
    `cargo build --release --locked -p rust-cli --bin ${BINARY_NAME} --target ${target}`,
  ].join("\n");
}

/** docker run 的参数：把仓库挂进容器，产物写回工作目录；发版要的环境变量透传进去。 */
export function dockerArgs({ image, script, workspace, env = {} }) {
  const args = ["run", "--rm", "-v", `${workspace}:/src`, "-w", "/src"];
  for (const [name, value] of Object.entries(env)) {
    if (value) args.push("-e", `${name}=${value}`);
  }
  args.push(image, "bash", "-lc", script);
  return args;
}

/** 编完的产物：工作目录下的 target/<triple>/release/zcode-rs。 */
export function artifactPath({ target }) {
  return join(root, "target", target, "release", BINARY_NAME);
}

/**
 * 在同一个镜像里跑一下产物：基线以上的 glibc 得能起它，才算真的兼容
 * （loader 遇到没装的符号版本会直接失败，报 “version `GLIBC_2.30' not found”）。
 */
export function verifyArgs({ image, workspace, relative }) {
  return [
    "run",
    "--rm",
    "-v",
    `${workspace}:/src`,
    "-w",
    "/src",
    image,
    `/src/${relative}`,
    "--version",
  ];
}

async function main() {
  const id = process.argv[2];
  const platform = platforms.find((item) => item.id === id);
  if (!platform) throw new Error(`Unknown platform ${id}`);
  if (platform.os !== "linux") throw new Error(`${id} is not a Linux platform`);
  if (!platform.glibcMin) throw new Error(`${id} has no glibcMin baseline in platforms.json`);
  if (!process.env.ZCODE_RELEASE_VERSION) {
    throw new Error("ZCODE_RELEASE_VERSION is not set; a release build would bump build-number");
  }
  const image = containerImage(platform.glibcMin);
  const script = containerScript({ target: platform.target });
  const env = {
    ZCODE_RELEASE_VERSION: process.env.ZCODE_RELEASE_VERSION,
    CARGO_TERM_COLOR: process.env.CARGO_TERM_COLOR,
    CARGO_INCREMENTAL: process.env.CARGO_INCREMENTAL,
  };
  process.stdout.write(`${id}: 在 ${image}（glibc ${platform.glibcMin}）里编译 ${platform.target}\n`);
  await execFileAsync(
    "docker",
    dockerArgs({ image, script, workspace: root, env }),
    {
      cwd: root,
      stdio: "inherit",
      maxBuffer: 64 * 1024 * 1024,
    },
  );
  const bytes = await readFile(artifactPath({ target: platform.target })).catch(() => {
    throw new Error(`${id}: 容器里没有编出 ${artifactPath({ target: platform.target })}`);
  });
  const required = requiredGlibc(bytes);
  const problems = glibcProblems(bytes, platform.glibcMin);
  if (problems.length) throw new Error(`${id}: ${problems.join(", ")}`);
  process.stdout.write(`${id}: 产物要求 glibc ${required}（基线 ${platform.glibcMin}）\n`);
  // 在同一个镜像里起一下：基线以上的 glibc 要真的能跑这个二进制。
  const relative = join("target", platform.target, "release", BINARY_NAME);
  await execFileAsync("docker", verifyArgs({ image, workspace: root, relative }), {
    cwd: root,
    stdio: "inherit",
  }).catch((error) => {
    throw new Error(`${id}: 产物在 ${image}（glibc ${platform.glibcMin}）里起不来：${error.message}`);
  });
}

if (process.argv[1] && join(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    await main();
  } catch (error) {
    process.stderr.write(`linux-build: ${error.message}\n`);
    process.exitCode = 1;
  }
}

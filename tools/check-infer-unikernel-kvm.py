#!/usr/bin/env python3
"""The inference unikernel on real KVM: an answer, every processor, and its page tables.

Boots hv2-infer-unikernel through hv2-core's `infer_unikernel` example, once to answer a
question and once for each of the guest's self-tests:

a. Answer: with --vcpus N, the guest reports `cpus : N`, reports its page tables
   (`paging : W^X ...`), answers "What is the capital of France?" with text containing
   "Paris", and reaches `done`.
b. Self-tests (`selftest=<name>`): each tries one access the page tables forbid and must
   end in a page fault (vector 14) with the error code that names the protection:

   | test      | access                         | error code                 |
   |-----------|--------------------------------|----------------------------|
   | null      | read address 0                 | 0x0  (not present, read)   |
   | text      | write to the guest's code      | 0x3  (present, write)      |
   | rodata    | write to a constant            | 0x3                        |
   | model     | write to the model             | 0x3                        |
   | guard     | write to the boot stack guard  | 0x2  (not present, write)  |
   | heap-exec | run a byte of the heap         | 0x11 (present, fetch)      |

   A guest printing `SELFTEST FAILED` is a failure, as is any other outcome.

Needs /dev/kvm, the guest ELF (built per crates/hv2-unikernel/.cargo/config.toml), the
example binary (cargo build --release -p hv2-core --example infer_unikernel), and a GGUF
model the engine reads (Qwen3-0.6B Q8_0 was used). Exits nonzero on any failure.
"""
import argparse, re, subprocess, sys

SELF_TESTS = {
    "null": 0x0,
    "text": 0x3,
    "rodata": 0x3,
    "model": 0x3,
    "guard": 0x2,
    "heap-exec": 0x11,
}
FAULT = re.compile(r"FAULT vector (\d+) error 0x([0-9a-f]+) rip 0x([0-9a-f]+) cr2 0x([0-9a-f]+)")


def boot(args, vcpus, timeout, *cmdline):
    command = [args.example, args.guest, args.model, "--vcpus", str(vcpus), "--mib",
               str(args.mib), "--timeout", str(timeout), *cmdline]
    result = subprocess.run(command, capture_output=True, text=True, timeout=timeout + 120)
    return result.stdout + result.stderr


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--example", required=True, help="the infer_unikernel example binary")
    parser.add_argument("--guest", required=True, help="hv2-infer-unikernel ELF")
    parser.add_argument("--model", required=True, help="a GGUF model")
    parser.add_argument("--vcpus", type=int, default=4)
    parser.add_argument("--mib", type=int, default=2048)
    args = parser.parse_args()

    failures = []

    out = boot(args, args.vcpus, 300, "n=16", "prompt=What is the capital of France?")
    checks = {
        f"cpus : {args.vcpus}": re.search(rf"^cpus\s*:\s*{args.vcpus}$", out, re.M),
        "paging : W^X": re.search(r"^paging\s*:\s*W\^X", out, re.M),
        "an answer naming Paris": re.search(r"^answer\s*:.*Paris", out, re.M),
        "done": re.search(r"^done$", out, re.M),
    }
    for what, found in checks.items():
        print(f"a. answer: {what}: {'ok' if found else 'MISSING'}")
        if not found:
            failures.append(f"answer: {what}")
    if failures:
        print(out)

    for test, expected in SELF_TESTS.items():
        out = boot(args, args.vcpus, 90, f"selftest={test}")
        fault = FAULT.search(out)
        if "SELFTEST FAILED" in out:
            verdict = "the access succeeded"
        elif not fault:
            verdict = "no fault reported"
        elif int(fault.group(1)) != 14:
            verdict = f"vector {fault.group(1)}, not 14"
        elif int(fault.group(2), 16) != expected:
            verdict = f"error {int(fault.group(2), 16):#x}, expected {expected:#x}"
        else:
            verdict = None
        detail = f"(error {fault.group(2)}, cr2 0x{fault.group(4)})" if fault else ""
        print(f"b. selftest={test}: {'ok ' + detail if verdict is None else 'FAILED: ' + verdict}")
        if verdict is not None:
            failures.append(f"selftest={test}: {verdict}")
            print(out)

    if failures:
        print("FAILED:\n  " + "\n  ".join(failures))
        return 1
    print("all checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())

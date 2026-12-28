#!/usr/bin/env python3
"""Verify installed nvEncodeAPI64.dll version and (optionally) MSVC x64 NVENC 12.1 ABI offsets."""

import argparse
import ctypes
import os
import subprocess
import sys
import tempfile
import urllib.request

NVENC_HEADER_URL = (
    "https://raw.githubusercontent.com/FFmpeg/nv-codec-headers/"
    "n12.1.14.0/include/ffnvcodec/nvEncodeAPI.h"
)

EXPECTED = {
    "NVENCAPI_VERSION": "0x0100000c",
    "NV_ENCODE_API_FUNCTION_LIST_VER": "0x7102000c",
    "NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER": "0x7101000c",
    "NV_ENC_PRESET_CONFIG_VER": "0xf104000c",
    "NV_ENC_CONFIG_VER": "0xf108000c",
    "NV_ENC_INITIALIZE_PARAMS_VER": "0xf106000c",
    "NV_ENC_CREATE_BITSTREAM_BUFFER_VER": "0x7101000c",
    "NV_ENC_REGISTER_RESOURCE_VER": "0x7104000c",
    "NV_ENC_MAP_INPUT_RESOURCE_VER": "0x7104000c",
    "NV_ENC_PIC_PARAMS_VER": "0xf106000c",
    "NV_ENC_LOCK_BITSTREAM_VER": "0xf101000c",
    "SIZE_NV_ENCODE_API_FUNCTION_LIST": "2552",
    "SIZE_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS": "1552",
    "SIZE_NV_ENC_PRESET_CONFIG": "5128",
    "SIZE_NV_ENC_CONFIG": "3584",
    "SIZE_NV_ENC_INITIALIZE_PARAMS": "1808",
    "SIZE_NV_ENC_CREATE_BITSTREAM_BUFFER": "776",
    "SIZE_NV_ENC_REGISTER_RESOURCE": "1536",
    "SIZE_NV_ENC_MAP_INPUT_RESOURCE": "1544",
    "SIZE_NV_ENC_PIC_PARAMS": "3360",
    "SIZE_NV_ENC_LOCK_BITSTREAM": "1552",
}

C_PROBE = r"""
#include <stdio.h>
#include <stddef.h>
#include <stdint.h>
#include <windows.h>
#include "nvEncodeAPI.h"

int main(void) {
    printf("NVENCAPI_VERSION=0x%08x\n", (unsigned)NVENCAPI_VERSION);
    printf("NV_ENCODE_API_FUNCTION_LIST_VER=0x%08x\n", (unsigned)NV_ENCODE_API_FUNCTION_LIST_VER);
    printf("NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER=0x%08x\n", (unsigned)NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
    printf("NV_ENC_PRESET_CONFIG_VER=0x%08x\n", (unsigned)NV_ENC_PRESET_CONFIG_VER);
    printf("NV_ENC_CONFIG_VER=0x%08x\n", (unsigned)NV_ENC_CONFIG_VER);
    printf("NV_ENC_INITIALIZE_PARAMS_VER=0x%08x\n", (unsigned)NV_ENC_INITIALIZE_PARAMS_VER);
    printf("NV_ENC_CREATE_BITSTREAM_BUFFER_VER=0x%08x\n", (unsigned)NV_ENC_CREATE_BITSTREAM_BUFFER_VER);
    printf("NV_ENC_REGISTER_RESOURCE_VER=0x%08x\n", (unsigned)NV_ENC_REGISTER_RESOURCE_VER);
    printf("NV_ENC_MAP_INPUT_RESOURCE_VER=0x%08x\n", (unsigned)NV_ENC_MAP_INPUT_RESOURCE_VER);
    printf("NV_ENC_PIC_PARAMS_VER=0x%08x\n", (unsigned)NV_ENC_PIC_PARAMS_VER);
    printf("NV_ENC_LOCK_BITSTREAM_VER=0x%08x\n", (unsigned)NV_ENC_LOCK_BITSTREAM_VER);
    printf("SIZE_NV_ENCODE_API_FUNCTION_LIST=%zu\n", sizeof(NV_ENCODE_API_FUNCTION_LIST));
    printf("SIZE_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS=%zu\n", sizeof(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS));
    printf("SIZE_NV_ENC_PRESET_CONFIG=%zu\n", sizeof(NV_ENC_PRESET_CONFIG));
    printf("SIZE_NV_ENC_CONFIG=%zu\n", sizeof(NV_ENC_CONFIG));
    printf("SIZE_NV_ENC_INITIALIZE_PARAMS=%zu\n", sizeof(NV_ENC_INITIALIZE_PARAMS));
    printf("SIZE_NV_ENC_CREATE_BITSTREAM_BUFFER=%zu\n", sizeof(NV_ENC_CREATE_BITSTREAM_BUFFER));
    printf("SIZE_NV_ENC_REGISTER_RESOURCE=%zu\n", sizeof(NV_ENC_REGISTER_RESOURCE));
    printf("SIZE_NV_ENC_MAP_INPUT_RESOURCE=%zu\n", sizeof(NV_ENC_MAP_INPUT_RESOURCE));
    printf("SIZE_NV_ENC_PIC_PARAMS=%zu\n", sizeof(NV_ENC_PIC_PARAMS));
    printf("SIZE_NV_ENC_LOCK_BITSTREAM=%zu\n", sizeof(NV_ENC_LOCK_BITSTREAM));
    return 0;
}
"""


def check_dll() -> None:
    dll = ctypes.WinDLL("nvEncodeAPI64.dll")
    ver = ctypes.c_uint32(0)
    rc = dll.NvEncodeAPIGetMaxSupportedVersion(ctypes.byref(ver))
    if rc != 0:
        sys.exit(f"FAIL: NvEncodeAPIGetMaxSupportedVersion returned {rc}")
    major, minor = ver.value >> 4, ver.value & 0xF
    print(f"nvEncodeAPI64.dll: max API {major}.{minor} (raw=0x{ver.value:x})")
    if (major, minor) < (12, 1):
        sys.exit(f"FAIL: driver API {major}.{minor} < required 12.1")


def verify_offsets(header_path: str | None) -> None:
    vswhere = r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe"
    if not os.path.exists(vswhere):
        sys.exit("FAIL: vswhere.exe not found (Visual Studio C++ tools required for --verify-offsets)")
    vs_path = subprocess.check_output(
        [
            vswhere,
            "-latest",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-property",
            "installationPath",
        ],
        text=True,
    ).strip()
    vcvars = os.path.join(vs_path, r"VC\Auxiliary\Build\vcvars64.bat")

    work_dir = os.path.join(tempfile.gettempdir(), "qc_nvenc_abi")
    os.makedirs(work_dir, exist_ok=True)
    hdr = header_path or os.path.join(work_dir, "nvEncodeAPI.h")
    if not os.path.exists(hdr):
        print(f"Downloading nv-codec-headers n12.1.14.0 -> {hdr}")
        urllib.request.urlretrieve(NVENC_HEADER_URL, hdr)

    c_path = os.path.join(work_dir, "probe.c")
    exe_path = os.path.join(work_dir, "probe.exe")
    bat_path = os.path.join(work_dir, "run.bat")
    with open(c_path, "w", encoding="utf-8") as f:
        f.write(C_PROBE)
    obj_path = os.path.join(work_dir, "probe.obj")
    with open(bat_path, "w", encoding="utf-8") as f:
        f.write(
            f'@echo off\ncall "{vcvars}" >nul\n'
            f'cl /nologo /I"{os.path.dirname(hdr)}" "{c_path}" /Fo:"{obj_path}" /Fe:"{exe_path}"\n'
            f'if errorlevel 1 exit /b 1\n"{exe_path}"\n'
        )
    proc = subprocess.run(["cmd", "/c", bat_path], capture_output=True, text=True)
    if proc.returncode != 0:
        sys.exit(f"FAIL: MSVC probe failed:\n{proc.stdout}\n{proc.stderr}")

    actual = {}
    for line in proc.stdout.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            actual[k.strip()] = v.strip()

    mismatches = [
        f"  {k}: expected {exp}, got {actual.get(k)}"
        for k, exp in EXPECTED.items()
        if actual.get(k) != exp
    ]
    if mismatches:
        sys.exit("FAIL: NVENC 12.1 ABI mismatch:\n" + "\n".join(mismatches))
    print(f"MSVC x64 NVENC 12.1 ABI check: {len(EXPECTED)}/{len(EXPECTED)} constants & sizes MATCH")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--verify-offsets",
        action="store_true",
        help="Compile & verify NVENC 12.1 struct sizes/versions with MSVC against nvEncodeAPI.h",
    )
    parser.add_argument("--header", default=None, help="Optional local path to nvEncodeAPI.h")
    args = parser.parse_args()

    check_dll()
    if args.verify_offsets:
        verify_offsets(args.header)


if __name__ == "__main__":
    main()

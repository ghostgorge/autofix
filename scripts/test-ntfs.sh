#!/usr/bin/env bash
# 制作一个 NTFS 镜像并核对 MFT 解析结果。需要 root、ntfs-3g 和 /dev/fuse。
# 可选参数：额外创建的小文件数量（默认 3000）。
set -euo pipefail
cd "$(dirname "$0")/.."
count=${1:-3000}
work=$(mktemp -d)
trap 'umount "$work/mnt" 2>/dev/null || true; rm -rf "$work"' EXIT
mkdir "$work/mnt"
truncate -s "$((256 + count / 200))M" "$work/ntfs.img"
mkntfs -q -F -c 4096 "$work/ntfs.img"
ntfs-3g "$work/ntfs.img" "$work/mnt"

python3 - "$work/mnt" "$count" <<'PY'
import os, sys
root, count = sys.argv[1], int(sys.argv[2])
j = lambda *p: os.path.join(root, *p)
open(j("empty.txt"), "w").close()
open(j("small.txt"), "w").write("常驻数据")
open(j("multi.bin"), "wb").write(b"x" * 3_000_000)
os.link(j("multi.bin"), j("hard.bin"))
with open(j("sparse.bin"), "wb") as f:
    f.truncate(50_000_000)
os.makedirs(j("照片", "2024 年", "a" * 200))
open(j("照片", "2024 年", "a" * 200, "很长的名字" * 20 + ".jpg"), "wb").write(b"1" * 5000)
# 大量硬链接会迫使文件名属性溢出到扩展记录。
open(j("many.bin"), "wb").write(b"y" * 9000)
os.makedirs(j("links"))
for i in range(60):
    os.link(j("many.bin"), j("links", f"link number {i} with a fairly long name.bin"))
# 交替写入再删除，制造碎片和空闲记录。
for i in range(count):
    d = j("bulk", f"d{i % 97}")
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, f"文件{i}.dat"), "wb") as f:
        f.write(b"z" * (i % 5000))
for i in range(0, count, 7):
    os.remove(j("bulk", f"d{i % 97}", f"文件{i}.dat"))
PY
sync
umount "$work/mnt"
ntfs-3g -o ro "$work/ntfs.img" "$work/mnt"
NTFS_IMAGE="$work/ntfs.img" NTFS_MOUNT="$work/mnt" \
  cargo test --test ntfs_image -- --ignored --nocapture

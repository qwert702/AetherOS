# 重新生成 Wayland 键位表（`wayland/keymap.xkb`）

`aether-compositor/src/wayland/keymap.xkb` 是**生成物**：合成器把它原样经
`wl_keyboard.keymap`（format=1 / XKB_V1）发给客户端。不要在编辑器里手改它 ——
下一次重新生成会覆盖。

## 为什么要展开

`xkb_keymap` 源文件通常长这样：

```
xkb_keymap {
    xkb_keycodes { include "evdev+aliases(qwerty)" };
    xkb_symbols { include "pc+us+inet(evdev)" };
    ...
};
```

`include` 意味着**读它的进程**要去 `/usr/share/X11/xkb` 找那些文件。Wayland
客户端（尤其是我们自己这套系统里的静态小工具）手上未必有这份数据 ——
那就等于收到一份解不开的键位表。所以发出去之前必须先展开成自包含文本。

## 步骤（只在 Linux 上做，需要有 `xkb-data` 与 `libxkbcommon`）

```sh
# 1) 展开：xkbcomp -xkb 会顺着 include 把整份表展开
cat > /tmp/base.xkb <<'EOF'
xkb_keymap {
    xkb_keycodes  { include "evdev+aliases(qwerty)" };
    xkb_types     { include "complete" };
    xkb_compat    { include "complete" };
    xkb_symbols   { include "pc+us+inet(evdev)" };
    xkb_geometry  { include "pc(pc105)" };
};
EOF
xkbcomp -xkb /tmp/base.xkb /tmp/out.xkb

# 2) 让 libxkbcommon 亲自解析一遍，再吐回标准文本
#    （它才是客户端那边真正解析这份文本的库；经它回炉的文件一定能被它再解析）
python3 - <<'PY'
import ctypes, ctypes.util
lib = ctypes.CDLL(ctypes.util.find_library("xkbcommon") or "libxkbcommon.so.0")
lib.xkb_context_new.restype = ctypes.c_void_p
lib.xkb_keymap_new_from_string.restype = ctypes.c_void_p
lib.xkb_keymap_new_from_string.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int, ctypes.c_int]
lib.xkb_keymap_get_as_string.restype = ctypes.c_void_p
lib.xkb_keymap_get_as_string.argtypes = [ctypes.c_void_p, ctypes.c_int]
ctx = lib.xkb_context_new(0)
km = lib.xkb_keymap_new_from_string(ctx, open("/tmp/out.xkb", "rb").read(), 1, 0)
assert km, "libxkbcommon 拒绝解析：展开结果不合法"
data = ctypes.string_at(lib.xkb_keymap_get_as_string(km, 1))
open("aether-compositor/src/wayland/keymap.xkb", "wb").write(data)
print(len(data))
PY
```

预期输出 49,000–50,000 字节。

## 生成后自查

```sh
cargo test -p aether-compositor embedded_keymap_is_self_contained
cargo test -p aether-compositor memfd_rewinds_to_zero_before_handoff   # 仅 Linux
```

第一条挡住三件事：文件里出现 `include`、不是以 `xkb_keymap` 开头、
以及"把 include 版直接存进来"（体积 < 10 KB）。第二条挡住 memfd 写完忘 seek ——
客户端会只读到 0 字节，而且只会报"解析失败"。

## 授权

内容来自 `xkb-data`（`xkeyboard-config`）展开后由 libxkbcommon 重新序列化，
上游许可是 MIT/X11，与项目的可商用约束一致。文件里没有引入任何新的第三方代码。

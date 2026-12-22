gpui_renderer_wgpu: Start per-window instance storage at 64 KiB, start
non-image atlas pages at 512x512, use 4 MiB initial device memory blocks, and
shrink oversized instance and path buffers after sustained low usage.

gpui_renderer_d3d11: Copy large opaque pictures, such as a wallpaper, instead of
sampling them again in every frame on Windows without a GPU.

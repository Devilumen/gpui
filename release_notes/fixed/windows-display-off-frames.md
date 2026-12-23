gpui_platform_windows: Windows stop drawing while the display is off and report `WindowVisibility::Hidden`, as on macOS. An animated window kept drawing at the full refresh rate for a dark screen.

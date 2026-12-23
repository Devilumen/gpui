gpui_platform_windows: Text that runs from left to right in fonts that have all
of its characters is now shaped without a DirectWrite text layout, which is
faster. The glyphs and their positions stay the same.

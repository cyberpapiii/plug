# shellcheck shell=bash
# Sign Plug.app for release and for local development, with the same steps so
# a development build that works predicts a release that does.
#
#   sign_app_bundle path/to/Plug.app IDENTITY [extra codesign options...]
#
# Signs inside-out. --deep is not used for signing on purpose: it misses the
# daemon in Resources and misapplies entitlements to Sparkle's helpers.
sign_app_bundle() {
  local app="$1" identity="$2"
  shift 2
  local sign=(codesign --force --sign "$identity" --options runtime "$@")
  local framework="$app/Contents/Frameworks/Sparkle.framework"
  local sparkle="$framework/Versions/Current"

  "${sign[@]}" "$sparkle/XPCServices/Installer.xpc"
  "${sign[@]}" --preserve-metadata=entitlements "$sparkle/XPCServices/Downloader.xpc"
  "${sign[@]}" "$sparkle/Autoupdate"
  "${sign[@]}" "$sparkle/Updater.app"
  "${sign[@]}" "$framework"
  "${sign[@]}" --identifier com.cyberpapiii.plug.daemon "$app/Contents/Resources/plug"
  "${sign[@]}" "$app"

  codesign --verify --deep --strict "$app"
  # The exact requirement the app and the CLI check at launch.
  codesign --verify \
    '-R=anchor apple generic and identifier "com.cyberpapiii.plug" and certificate leaf[subject.OU] = "HJF7LN64XX"' \
    "$app"
}

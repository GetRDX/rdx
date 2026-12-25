// The Windows presenter's diagnostics: one line to the debugger's output, where the RDX app writes its own log
// (crates/rdx-app-windows, window/win/bridge.rs, `debug_line`), as "rdx presenter: <message>". Never a frame's
// contents or an address. Any thread.
#pragma once

#include <windows.h>

#include <cstdarg>
#include <cstdio>

namespace rdx_windows {

#if defined(__clang__) || defined(__GNUC__)
__attribute__((format(printf, 1, 2)))
#endif
inline void DebugLine(const char* format, ...) {
  char message[256];
  va_list arguments;
  va_start(arguments, format);
  std::vsnprintf(message, sizeof message, format, arguments);
  va_end(arguments);
  char line[sizeof message + 32];
  std::snprintf(line, sizeof line, "rdx presenter: %s\n", message);
  OutputDebugStringA(line);
}

}  // namespace rdx_windows

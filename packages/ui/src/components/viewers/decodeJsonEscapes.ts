// Consume escaped backslashes in pairs so a literal \\uXXXX stays literal.
export function decodeJsonEscapes(text: string): string {
  return text.replace(/\\\\|\\\/|\\u([\da-fA-F]{4})/g, (match, hex) => {
    if (hex == null) {
      return match === "\\/" ? "/" : match;
    }

    const code = Number.parseInt(hex, 16);
    // Quotes, backslashes and control characters must stay escaped in JSON.
    if (code === 0x22 || code === 0x5c || code < 0x20) {
      return match;
    }
    return String.fromCharCode(code);
  });
}

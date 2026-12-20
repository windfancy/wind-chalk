/* 轻量 Markdown → DOM（不用 innerHTML，模型输出按文本节点构建，天然免疫 XSS）。 */

export function renderMarkdown(text) {
  const fragment = document.createDocumentFragment();
  const parts = String(text ?? "").split("```");
  parts.forEach((part, index) => {
    if (index % 2 === 1) {
      const pre = document.createElement("pre");
      const code = document.createElement("code");
      code.textContent = part.replace(/^\n/, "").replace(/\n$/, "");
      pre.append(code);
      fragment.append(pre);
    } else if (part.length > 0) {
      appendInline(fragment, part);
    }
  });
  return fragment;
}

function appendInline(container, text) {
  const lines = text.split("\n");
  lines.forEach((line, index) => {
    if (line.length > 0) {
      appendInlineTokens(container, line);
    }
    if (index < lines.length - 1) {
      container.append(document.createElement("br"));
    }
  });
}

function appendInlineTokens(container, line) {
  const pattern = /(`[^`]+`|\*\*[^*]+\*\*)/g;
  let lastIndex = 0;
  let match;
  while ((match = pattern.exec(line)) !== null) {
    if (match.index > lastIndex) {
      container.append(document.createTextNode(line.slice(lastIndex, match.index)));
    }
    const token = match[0];
    if (token.startsWith("`")) {
      const code = document.createElement("code");
      code.textContent = token.slice(1, -1);
      container.append(code);
    } else {
      const strong = document.createElement("strong");
      strong.textContent = token.slice(2, -2);
      container.append(strong);
    }
    lastIndex = match.index + token.length;
  }
  if (lastIndex < line.length) {
    container.append(document.createTextNode(line.slice(lastIndex)));
  }
}

export function plainText(text) {
  return String(text ?? "").replace(/```/g, "");
}

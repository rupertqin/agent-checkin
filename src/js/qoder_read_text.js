(() => {
    const parts = [];
    const collect = (root) => {
        if (root.innerText) parts.push(root.innerText);
        for (const el of root.querySelectorAll('*')) {
            if (el.shadowRoot) collect(el.shadowRoot);
        }
    };
    if (document.body) collect(document.body);
    return parts.join('\n');
})()

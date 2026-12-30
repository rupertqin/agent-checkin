(() => {
    const dialog = document.querySelector('[role="dialog"]');
    const closeBtn = dialog && dialog.querySelector('button');
    if (closeBtn) {
        closeBtn.click();
        return 'closed';
    }
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', code: 'Escape', keyCode: 27, which: 27, bubbles: true }));
    return 'closed';
})()

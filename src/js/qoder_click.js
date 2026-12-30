(async () => {
    const btns = Array.from(document.querySelectorAll('button'));
    const b = btns.find(x => /^(立即领取|领取|claim|claim now)$/i.test((x.innerText || '').trim()) && !x.disabled);
    if (b) { b.click(); return 'clicked'; }
    return 'none';
})()

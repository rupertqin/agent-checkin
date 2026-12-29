(async () => {
    try {
        const s = await window.__wbInvoke('auth:getCheckinStatus');
        return !!s;
    } catch (e) {
        return false;
    }
})()

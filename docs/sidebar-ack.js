// Codex functions.exec 中用 text(ack(threadId, result)) 展示发信回执。
// 原 ID 可用 load('zerg:sent:'+n) 取回。已发出不代表对方已处理。
function ack(to,r){
  const c=r?.content
  if(r?.isError||!Array.isArray(c)||c.length!==1||c[0]?.type!=='text')return r
  try{
    if(Object.keys(r).some(k=>k!=='content'&&k!=='isError'))return r
    if(typeof c[0].text!=='string'||Object.keys(c[0]).length!==2)return r
    const a=JSON.parse(c[0].text)
    const id=x=>typeof x==='string'&&/^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(x)
    if(Object.keys(a).length!==2||a.threadId!==to||!id(to)||!id(a.turnId))return r
    const n=(load('zerg:sent')||0)+1
    if(!Number.isSafeInteger(n)||n<1||load('zerg:sent:'+n)!=null)return r
    store('zerg:sent',n)
    store('zerg:sent:'+n,a)
    return '已发出 #'+n
  }catch{return r}
}

# 重复正文引用

嵌入已有 `functions.exec`，如 `row[3]=ref([project,plan,role,"brief"],sig,row[3],ok,final)`。查询、状态、工具标记、独立消息和错误照旧。

```js
function ref(k,s,v,ok,final){
  const key='sidebar', a=load(key)||{n:0,m:{}}
  const valid=x=>typeof x==='string'&&x.trim()
  if(final||!Array.isArray(k)||k.length!==4||![...k].every(valid)){
    a.m={}
    store(key,a)
    return v
  }
  const i=JSON.stringify(k), p=a.m[i]
  if(ok!==true||!valid(s)||!valid(v)||v.length<64){
    delete a.m[i]
    store(key,a)
    return v
  }
  if(p?.n&&p.s===s&&p.v===v)return '[同'+p.n+']'
  a.m[i]={s,v,n:++a.n}
  store(key,a)
  return '['+a.n+']'+v
}
```

签名 s 用绑定、版本、轮次、状态、消息 ID 和全文的无敏稳定摘要。reportLatest 须确认页衔接含原锚且仅追加推理或成功工具，完成时签名含整页。waitRole 限正常超时。brief 按岗改用批次及完整 task 的摘要。

首见或正常连续且原锚可见才置 ok。切换、缺口、截断、阻塞、失锚或无法安全精确比较时，对受影响的原键传 ok=false，仅清该键并全显。

store/load 仅在同一会话的 functions.exec 间共享，键、摘要和展示正文须脱敏，禁存票据、宿主原文和证据包。来源不明或上下文恢复时传 k=[]，复核及终验传 final=true，均清全部锚并全显。

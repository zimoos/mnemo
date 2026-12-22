import http from 'node:http'
import {readFileSync} from 'node:fs'
import {randomUUID, createHash} from 'node:crypto'
import {execFile} from 'node:child_process'
import {homedir} from 'node:os'
const host = '127.0.0.1:18463'
const html = readFileSync(new URL('./index.html', import.meta.url))
const labels = {identity:'身份证正面', company:'营业执照'}
let request, enabled = null, probe
function invoke(verb,id) {
  execFile('/usr/bin/open',['-g','-a',homedir()+'/Applications/MnemoDelivery.app','mnemo-delivery://'+verb+'/'+id],err=>{
    if (!err) return
    if(verb==='probe') enabled=false
    else if(request?.id===id) request.state='error'
  })
}
function close(r) {
  if(!r || r.closed) return
  clearTimeout(r.timer)
  r.state='closing'
  invoke('close',r.id)
}
function check(){
  probe=randomUUID()
  invoke('probe',probe)
  const pending=probe
  setTimeout(()=>{if(probe===pending && enabled===null)enabled=false},5000)
}
function info(){
  return {enabled,state:request?.state??'idle',name:labels[request?.kind],count:request?.count}
}
async function handle(req,res) {
  const end=(status,data)=>{res.writeHead(status); res.end(JSON.stringify(data))}
  res.setHeader('Cache-Control','no-store')
  res.setHeader('X-Frame-Options','DENY')
  res.setHeader('Content-Type','application/json; charset=utf-8')
  if(req.headers.host!==host) return end(403,{})
  if(req.method==='GET'){
    if(req.url==='/'){res.setHeader('Content-Type','text/html; charset=utf-8');return res.end(html)}
    if(req.url==='/state') return end(200,info())
    return end(404,{})
  }
  if(req.method!=='POST')return end(405,{})
  if(req.url.startsWith('/native/')){
    const id=req.url.slice(8)
    if(!id || (id!==probe && id!==request?.id)) return end(403,{})
    let body=''
    for await(const part of req){body+=part;if(body.length>160)return end(400,{})}
    const [state,digest]=body.split(' ')
    if(id===probe) enabled=state==='enabled'
    else if(request?.id===id) {
      if(state==='closed'){
        request.closed=true
        request.state=request.count?'received':'idle'
        clearTimeout(request.timer)
      } else if(state==='ready' && request.state==='waiting' && /^[a-f0-9]{64}$/.test(digest)){
        request.state='ready';request.digest=digest
        clearTimeout(request.timer)
        request.timer=setTimeout(()=>close(request),180000)
      } else if(['disabled','error','cancelled','unavailable'].includes(state)){
        if(state==='disabled') enabled=false
        request.state=state;clearTimeout(request.timer)
      }
    }
    return end(200,{})
  }
  if(req.headers.origin!=='http://'+host || req.headers['x-mnemo']!=='upload')return end(403,{})
  const kind=req.url.split('/')[2]
  if(req.url==='/check'){enabled=null;check()}
  else if(req.url==='/settings')execFile('/usr/bin/open',['x-apple.systempreferences:com.apple.LoginItems-Settings.extension'])
  else if(req.url==='/cancel')close(request)
  else if(req.url==='/request/'+kind && Object.hasOwn(labels,kind)){
    close(request)
    const r=request={id:randomUUID(),kind,state:'waiting'}
    r.timer=setTimeout(()=>{if(r===request && r.state==='waiting'){close(r);r.state='error'}},60000)
    invoke(kind,r.id)
  }else if(req.url==='/upload'){
    const r=request
    if(r?.state!=='ready')return end(409,{})
    const hash=createHash('sha256')
    let count=0
    for await(const chunk of req){count+=chunk.length;hash.update(chunk)}
    if(r!==request||r.state!=='ready'||hash.digest('hex')!==r.digest)return end(422,{})
    r.count=count
    close(r)
  }else return end(404,{})
  end(200,info())
}
http.createServer((req,res)=>handle(req,res).catch(()=>res.destroy())).listen(18463,'127.0.0.1',check)

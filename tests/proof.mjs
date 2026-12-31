// Independent RFC 9421 client used by the raw HTTP and WebSocket fixtures.
import {createHash,createPrivateKey,createPublicKey,randomBytes,sign} from "node:crypto";
import {mkdirSync,readFileSync,writeFileSync} from "node:fs";
import {promisify} from "node:util";
import {join} from "node:path";
import {pathToFileURL} from "node:url";

const digest = (s, format="hex") => createHash("sha256").update(s).digest(format);
const signAsync = promisify(sign);
const keys = new Map();
function pair(id, base) {
  if (keys.has(id)) return keys.get(id);
  let bytes = randomBytes(64);
  if (process.env.TING_CONFIG_DIR && base) {
    const dir = join(process.env.TING_CONFIG_DIR,"identities",digest(base+"\ndefault"));
    mkdirSync(dir,{recursive:true,mode:0o700});
    const file = join(dir,digest(id)+".key");
    try { writeFileSync(file,bytes,{flag:"wx",mode:0o600}); }
    catch (e) { if (e.code !== "EEXIST") throw e; bytes = readFileSync(file); }
  }
  function privateKey(oid,seed) {
    return createPrivateKey({format:"der",type:"pkcs8",key:Buffer.concat([
      Buffer.from("302e020100300506032b65"+oid+"04220420","hex"),seed])});
  }
  const signing = privateKey("70",bytes.subarray(0,32));
  const enc = privateKey("6e",bytes.subarray(32));
  const pub = k => createPublicKey(k).export({format:"der",type:"spki"}).subarray(-32).toString("base64");
  const value = {signing, public:pub(signing)+" "+pub(enc)};
  keys.set(id,value);
  return value;
}
export async function proof(method,authority,path,headers,body="",base) {
  const h = Object.fromEntries(Object.entries(headers).map(([k,v])=>[k.toLowerCase(),v]));
  let id = h["x-ting-identity"] ?? h["x-ting-session"];
  if (!id && h["x-ting-harness"]) id=h["x-ting-harness"]+":"+h["x-ting-external"];
  if (!id && h.authorization?.startsWith("Bearer ting_")) {
    try {
      const token=JSON.parse(Buffer.from(h.authorization.slice(12),"base64url"));
      id=JSON.parse(token.c[0].i).identity;
    } catch {}
  }
  if (!id || id==="*") return {};
  const k = pair(id,base);
  const result={"x-ting-keys":k.public};
  if (!(method==="PATCH" && /^\/v1\/tings\/[^/]+\/transfers\/[^/]+\/data$/.test(path.split("?")[0])))
    result["content-digest"]="sha-256=:"+digest(body,"base64")+":";
  Object.assign(h,result);
  const fields={"@method":method,"@authority":authority,"@request-target":path};
  for (const name of ["authorization","x-ting-identity","x-ting-session","x-ting-harness",
    "x-ting-external","x-ting-lease","idempotency-key","range","upload-offset",
    "if-match","if-none-match","if-range","x-ting-keys","content-digest"])
    if (name in h) fields[name]=h[name];
  const params='("'+Object.keys(fields).join('" "')+'");created='+Math.floor(Date.now()/1000)+
    ';nonce="'+randomBytes(16).toString("hex")+'";alg="ed25519";tag="ting-v1"';
  fields["@signature-params"]=params;
  const message=Object.entries(fields).map(([name,value])=>'"'+name+'": '+value).join("\n");
  result["signature-input"]="ting="+params;
  result.signature="ting=:"+(await signAsync(null,Buffer.from(message),k.signing)).toString("base64")+":";
  return result;
}
if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const {method,path,headers,body,body_b64}=JSON.parse(readFileSync(0));
  const base=process.env.TING_URL;
  const payload=body_b64!==undefined?Buffer.from(body_b64,"base64"):body;
  console.log(JSON.stringify(await proof(method,new URL(base).host,path,headers,payload,base)));
}

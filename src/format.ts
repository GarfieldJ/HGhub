export const fmtTime=(value:number)=>{const s=Math.max(0,Math.floor(Number.isFinite(value)?value:0));return `${Math.floor(s/60)}:${(s%60).toString().padStart(2,"0")}`;};
export const cleanDisplayText=(value?:string|null)=>{if(!value||!value.includes("\\u"))return value??"";return value.replace(/\\u([0-9a-fA-F]{4})/g,(_,hex)=>String.fromCharCode(parseInt(hex,16)));};

//! Cells for the charged reads of long inputs (restactd#2046): the default sort of a typed array and the reading of a number
//! from a long text must give the values the plain algorithms give, whatever the length, the type or the window a long input
//! crosses.

use super::run;

fn same(script: &str, what: &str) {
    match run(script.as_bytes(), b"") {
        Ok(out) => {
            let out = String::from_utf8_lossy(&out).into_owned();
            assert!(out.contains("same"), "{what}: {out}");
        }
        Err(e) => panic!("{what}: the call ended {}: {}", e.code, e.message),
    }
}

/// Fills a typed array with seeded values and edge values (each type's least and greatest, 0, and for a float -0, NaN and
/// the infinities), then checks that its default sort and toSorted are byte for byte the comparison sort of the same values.
const TA_SORT: &str = "var seed=12345;function rnd(){seed=(seed*1103515245+12345)%2147483648;return seed}\n\
function cmp(a,b){if(a!==a)return b!==b?0:1;if(b!==b)return -1;if(a<b)return -1;if(a>b)return 1;if(a===0&&b===0){var sa=1/a<0,sb=1/b<0;return sa===sb?0:sa?-1:1}return 0}\n\
function fill(T,n){var big=T===BigInt64Array||T===BigUint64Array,fl=T===Float16Array||T===Float32Array||T===Float64Array,bits=T.BYTES_PER_ELEMENT*8;\n\
var signed=!(T===Uint8Array||T===Uint8ClampedArray||T===Uint16Array||T===Uint32Array||T===BigUint64Array);var a=new T(n);\n\
for(var i=0;i<n;i++){var r=rnd()%16,v;\n\
if(big){v=r===0?(signed?-(1n<<63n):0n):r===1?(signed?(1n<<63n)-1n:(1n<<64n)-1n):r<4?BigInt(r):BigInt(rnd())*BigInt(rnd())*(r&1?-1n:1n);}\n\
else if(fl){v=r===0?NaN:r===1?-0:r===2?0:r===3?Infinity:r===4?-Infinity:r===5?-Number.MIN_VALUE:r===6?Number.MAX_VALUE:r===7?-Number.MAX_VALUE:(rnd()-1073741824)/(r&3?1:65536)*(r>12?1e30:1);}\n\
else{var lo=signed?-Math.pow(2,bits-1):0,hi=signed?Math.pow(2,bits-1)-1:Math.pow(2,bits)-1;v=r===0?lo:r===1?hi:r===2?0:r===3?lo+1:(r<8?rnd()%7:rnd()*2+(rnd()&1));}\n\
a[i]=v;}return a}\n\
function invoke(i){var T=globalThis[TYPE],big=T===BigInt64Array||T===BigUint64Array;\n\
for(var n of [2049,5000,20000]){var a=fill(T,n),ref=Array.from(a);ref.sort(big?function(x,y){return x<y?-1:x>y?1:0}:cmp);var rt=new T(ref);\n\
var s1=a.toSorted();a.sort();var u1=new Uint8Array(a.buffer),u2=new Uint8Array(rt.buffer),u3=new Uint8Array(s1.buffer);\n\
for(var j=0;j<u1.length;j++){if(u1[j]!==u2[j])return TYPE+' n='+n+' sort differs at byte '+j;if(u3[j]!==u2[j])return TYPE+' n='+n+' toSorted differs at byte '+j;}}\n\
return 'same'}";

macro_rules! ta_sort_cases {
    ($($name:ident => $ty:literal;)*) => {$(
        #[test]
        fn $name() {
            same(&format!("var TYPE = '{}';\n{}", $ty, TA_SORT), $ty);
        }
    )*};
}

ta_sort_cases! {
    int8_array_default_sort_matches_the_comparison_sort => "Int8Array";
    uint8_array_default_sort_matches_the_comparison_sort => "Uint8Array";
    uint8_clamped_array_default_sort_matches_the_comparison_sort => "Uint8ClampedArray";
    int16_array_default_sort_matches_the_comparison_sort => "Int16Array";
    uint16_array_default_sort_matches_the_comparison_sort => "Uint16Array";
    int32_array_default_sort_matches_the_comparison_sort => "Int32Array";
    uint32_array_default_sort_matches_the_comparison_sort => "Uint32Array";
    float16_array_default_sort_matches_the_comparison_sort => "Float16Array";
    float32_array_default_sort_matches_the_comparison_sort => "Float32Array";
    float64_array_default_sort_matches_the_comparison_sort => "Float64Array";
    big_int64_array_default_sort_matches_the_comparison_sort => "BigInt64Array";
    big_uint64_array_default_sort_matches_the_comparison_sort => "BigUint64Array";
}

/// Numbers read from texts that cross the read windows: leading zeros, long digit runs, fractions, exponents and white space.
const NUMBERS: &str = "function eqv(a,b,m){if(!(a===b||(a!==a&&b!==b)))throw new Error(m+': '+a+' vs '+b)}\n\
function invoke(i){var R=function(s,n){return s.repeat(n)};var EM=String.fromCharCode(0x2003);\n\
for(var n of [1,100,2047,2048,2049,4095,4096,4097,9000]){\n\
eqv(Number(R('0',n)+'1'),1,'zeros'+n);eqv(Number(R('1',n)),n>=309?Infinity:n>20?Number(R('1',20)+'e'+(n-20)):Number(R('1',n)),'ones'+n);\n\
eqv(Number('0.'+R('0',n)+'1'),n<323?Number('1e-'+(n+1)):0,'frac'+n);eqv(Number('1e'+R('0',n)+'2'),100,'exp'+n);\n\
eqv(Number('1e-'+R('0',n)+'2'),0.01,'negexp'+n);eqv(Number(R(' ',n)+'12'+R(' ',n)),12,'spaces'+n);\n\
eqv(Number(R(EM,n)+'7'+R(EM,n)),7,'wide spaces'+n);eqv(Number(R(' ',n)),0,'only spaces'+n);\n\
eqv(Number('1'+R('0',n)+'e-'+n),1,'mantissa'+n);eqv(Number(R('a',n)),NaN,'letters'+n);eqv(Number(R('1',n)+'x'),NaN,'trailing'+n);\n\
eqv(parseFloat(R(' ',n)+'1.5'+R('0',n)+'x'),1.5,'parseFloat'+n);eqv(parseInt(R(' ',n)+'-77z'),-77,'parseInt'+n);\n\
eqv(BigInt(R(' ',n)+'1'+R('0',n)+R(' ',n)).toString().length,n+1,'BigInt'+n);\n\
eqv(Number('1e'+R('9',n)),n<3?Number('1e'+R('9',n)):Infinity,'big exponent'+n);}\n\
return 'same'}";

#[test]
fn numbers_read_from_long_texts_keep_their_values() {
    same(NUMBERS, "numbers");
}

/// Moves values with shift, unshift and splice and copies them with toReversed at lengths around the move chunk (65,536
/// values on a 64-bit build, 131,072 on the runner) and checks every value and length the plain algorithms give.
const ARRAY_MOVES: &str = "function eqv(a,b,m){if(a!==b)throw new Error(m+': '+a+' vs '+b)}\n\
function val(x){return typeof x==='object'?x.v:x}\n\
function seq(n){var a=[];for(var k=0;k<n;k++)a.push(k);return a}\n\
function invoke(i){for(var n of [1,2,3,65535,65536,65537,65538,131071,131072,131073,131074]){\n\
var a=[];for(var k=0;k<n;k++)a.push(n<=65538?{v:k}:k);var h=val(a.shift());eqv(h,0,'shift head '+n);eqv(a.length,n-1,'shift length '+n);\n\
for(var k=0;k<n-1;k++)if(val(a[k])!==k+1)eqv(val(a[k]),k+1,'shift '+n+' at '+k);eqv(a[n-1],undefined,'shift tail '+n);eqv(a.hasOwnProperty(n-1),false,'shift own tail '+n);\n\
var b=seq(n);eqv(b.unshift('x','y','z'),n+3,'unshift result '+n);eqv(b.length,n+3,'unshift length '+n);eqv(b.join('').slice(0,4),'xyz0','unshift head '+n);\n\
for(var k=0;k<n;k++)if(b[k+3]!==k)eqv(b[k+3],k,'unshift '+n+' at '+k);\n\
var c=seq(n);eqv(c.unshift(-1),n+1,'unshift one '+n);eqv(c[0],-1,'unshift one head '+n);eqv(c[n],n-1,'unshift one tail '+n);\n\
var d=seq(n);var r=d.splice(0,2);eqv(r.length,Math.min(2,n),'splice result '+n);eqv(d.length,Math.max(n-2,0),'splice length '+n);\n\
for(var k=0;k<d.length;k++)if(d[k]!==k+2)eqv(d[k],k+2,'splice '+n+' at '+k);eqv(d.hasOwnProperty(n-1),false,'splice own tail '+n);\n\
var e=seq(n);e.splice(1,0,'p','q');eqv(e.length,n+2,'splice insert length '+n);eqv(e[1],'p',n+' p');eqv(e[n+1],n>1?n-1:'q','splice insert tail '+n);\n\
var f=seq(n);var g=f.toReversed();eqv(g.length,n,'toReversed length '+n);for(var k=0;k<n;k++)if(g[k]!==n-1-k)eqv(g[k],n-1-k,'toReversed '+n+' at '+k);\n\
if(n>1){var o={length:n};o[0]='a';o[n-1]='z';var t=Array.prototype.toReversed.call(o);eqv(t[0],'z','generic toReversed head '+n);eqv(t[n-1],'a','generic toReversed tail '+n);eqv(t.length,n,'generic toReversed length '+n);}a=b=c=d=e=f=g=o=t=null;}\n\
var u=[1,2];Object.freeze(u);try{u.unshift(0);eqv(1,0,'frozen unshift')}catch(x){eqv(x instanceof TypeError,true,'frozen unshift throws')}eqv(u.length,2,'frozen length');\n\
var w=[1,2,3];Object.defineProperty(w,'length',{writable:false});try{w.unshift(0);eqv(1,0,'fixed-length unshift')}catch(x){eqv(x instanceof TypeError,true,'fixed-length unshift throws')}\n\
var many=seq(60000);var big=seq(5);big.unshift.apply(big,many);eqv(big.length,60005,'unshift many');eqv(big[59999],59999,'unshift many last arg');eqv(big[60000],0,'unshift many first value');\n\
return 'same'}";

#[test]
fn arrays_moved_in_place_keep_their_values() {
    same(ARRAY_MOVES, "array moves");
}

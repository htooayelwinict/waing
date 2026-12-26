//! Validate the renderer's canvas PNG before storing a Slack icon. Ordinary
//! user avatar uploads retain the separate size and dimensions contract.
use std::ffi::{c_int,c_uint,c_ulong};

#[link(name="z")]
unsafe extern "C" {
    fn crc32(crc:c_ulong, bytes:*const u8, len:c_uint)->c_ulong;
    fn uncompress2(out:*mut u8, size:*mut c_ulong, input:*const u8, used:*mut c_ulong)->c_int;
}

fn word(bytes:&[u8])->u32 {
    u32::from_be_bytes(bytes[..4].try_into().expect("bounded PNG field"))
}

pub(crate) fn whole(png:&[u8])->bool {
    if !super::valid_png(png) || png.len()<33 || png[24]!=8 || png[26..29]!=[0,0,0] {
        return false;
    }
    let channels=match png[25] {0=>1,2=>3,4=>2,6=>4,_=>return false};
    let side=word(&png[16..]) as usize;
    let stride=1+side*channels;
    let mut compressed=Vec::new();
    let mut pos=8;
    let mut finished=false;
    while png.len()-pos>=12 {
        let n=word(&png[pos..]) as usize;
        if n>png.len()-pos-12 {return false;}
        let chunk=&png[pos+4..pos+8+n];
        // SAFETY: The buffer is an immutable slice inside the 2 MiB input.
        let checksum=unsafe {crc32(0,chunk.as_ptr(),chunk.len() as c_uint)};
        if checksum!=word(&png[pos+8+n..]) as c_ulong {return false;}
        match &chunk[..4] {
            b"IHDR" if pos!=8=>return false,
            b"IDAT"=>compressed.extend_from_slice(&chunk[4..]),
            b"IEND"=>{
                finished=n==0 && pos+12==png.len();
                break;
            }
            _=>{}
        }
        pos+=n+12;
    }
    if !finished || compressed.is_empty() {return false;}
    // A square canvas has at most 2000 rows of 8001 bytes each.
    let mut pixels=vec![0u8;side*stride];
    let mut size=pixels.len() as c_ulong;
    let mut used=compressed.len() as c_ulong;
    // SAFETY: Nonoverlapping initialized buffers remain alive throughout the
    // call. Both in/out lengths start at the exact corresponding capacity.
    let ok=unsafe {uncompress2(pixels.as_mut_ptr(),&mut size,compressed.as_ptr(),&mut used)};
    ok==0 && size as usize==pixels.len() && used as usize==compressed.len()
        && pixels.chunks_exact(stride).all(|row|row[0]<=4)
}

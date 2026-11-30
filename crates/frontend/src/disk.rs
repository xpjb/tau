//! Private client file bounds. Only disposable hashed downloads are evicted;
//! authored imports and arbitrary user export destinations are never collected.
use anyhow::{Result,ensure};
use std::{path::{Path,PathBuf},time::{Duration,SystemTime}};
pub(crate) fn files(root:&Path)->Result<Vec<(PathBuf,u64,SystemTime)>> {
    if !root.exists() {return Ok(vec![]);}
    let mut pending=vec![(root.to_owned(),0)];let mut files=vec![];let mut entries=0;
    while let Some((path,depth))=pending.pop() {
        ensure!(depth<=8,"Private storage tree is too deep; inspect it before adding files");
        for entry in std::fs::read_dir(path)? {
            let entry=entry?;entries+=1;ensure!(entries<=100000,"Private storage entry quota reached");
            let kind=entry.file_type()?;
            if kind.is_dir() {pending.push((entry.path(),depth+1));}
            else if kind.is_file() {let meta=entry.metadata()?;files.push((entry.path(),meta.len(),meta.modified()?));}
        }
    }Ok(files)
}
pub(crate) fn admit_import(root:&Path,size:u64)->Result<()> {
    let files=files(root)?;
    ensure!(files.len()<8192 && files.iter().map(|(_,size,_)|size).sum::<u64>().saturating_add(size)<=2*1024*1024*1024,
        "Saved attachment storage is full (2 GiB / 8192 files). Remove authored attachments explicitly before importing more");Ok(())
}
pub(crate) fn collect_downloads(root:&Path,target:&Path,size:u64,limit:u64)->Result<()> {
    let mut files=files(root)?.into_iter().filter(|(path,_,_)|path.strip_prefix(root).is_ok_and(|relative|
        relative.components().count()==3 && relative.components().all(|c|c.as_os_str().to_str().is_some_and(|s|s.len()==64 && s.bytes().all(|b|b.is_ascii_hexdigit()))))).collect::<Vec<_>>();
    files.sort_by_key(|(_,_,time)|*time);
    let mut bytes=files.iter().filter(|(path,_,_)|path!=target).map(|(_,size,_)|size).sum::<u64>().saturating_add(size);
    let mut count=files.len()+1;
    for (path,size,time) in files {
        if path==target {continue;}
        let expired=SystemTime::now().duration_since(time).unwrap_or_default()>Duration::from_secs(7*24*3600);
        if bytes<=limit && count<=4096 && !expired {continue;}
        std::fs::remove_file(&path)?;bytes=bytes.saturating_sub(size);count=count.saturating_sub(1);
        if let Some(parent)=path.parent() {let _=std::fs::remove_dir(parent);}
    }
    ensure!(bytes<=limit,"Active export exceeds the disposable download cache quota");Ok(())
}

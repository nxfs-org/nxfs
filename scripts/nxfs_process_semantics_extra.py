#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

"""NXFS black-box process/path/metadata tests. Usage: python3 nxfs_process_semantics_extra.py MOUNT"""
import errno, fcntl, hashlib, os, shutil, struct, subprocess, sys, tempfile, time
from pathlib import Path

P=F=S=0
def report(status,name,detail=""):
    global P,F,S
    if status=="PASS": P+=1
    elif status=="FAIL": F+=1
    else: S+=1
    print(f"[{status}] {name}" + (f" — {detail}" if detail else ""),flush=True)
def run(name,fn):
    try: fn(); report("PASS",name)
    except NotImplementedError as e: report("SKIP",name,str(e))
    except Exception as e: report("FAIL",name,f"{type(e).__name__}: {e}")
def err(code,fn):
    try: fn()
    except OSError as e:
        if e.errno!=code: raise AssertionError(f"expected errno {code}, got {e.errno}: {e}")
        return
    raise AssertionError(f"expected errno {code}; operation succeeded")

def main():
    global P,F,S
    if len(sys.argv)!=2: print(f"Usage: {sys.argv[0]} MOUNT"); return 2
    root=Path(sys.argv[1]).resolve()
    if not root.is_dir(): print("Mount path is not a directory"); return 2
    w=Path(tempfile.mkdtemp(prefix=".nxfs-process-extra-",dir=root))
    tests=[]
    def add(n,fn): tests.append((n,fn))

    def mkdir_existing():
        d=w/"mkdir-existing"; d.mkdir(); err(errno.EEXIST,lambda:os.mkdir(d))
    add("mkdir existing directory returns EEXIST",mkdir_existing)

    def mkdir_file():
        p=w/"mkdir-file"; p.write_bytes(b"x"); err(errno.EEXIST,lambda:os.mkdir(p)); assert p.read_bytes()==b"x"
    add("mkdir over regular file returns EEXIST",mkdir_file)

    def unlink_dir():
        d=w/"unlink-dir"; d.mkdir(); err(errno.EISDIR,lambda:os.unlink(d)); assert d.is_dir()
    add("unlink directory is rejected",unlink_dir)

    def enotdir():
        p=w/"notdir"; p.write_bytes(b"x"); err(errno.ENOTDIR,lambda:os.stat(p/"child"))
    add("regular file as path parent returns ENOTDIR",enotdir)

    def loop():
        a,b=w/"loop-a",w/"loop-b"; os.symlink("loop-b",a); os.symlink("loop-a",b)
        try: err(errno.ELOOP,lambda:os.stat(a))
        except OSError as e:
            if e.errno in (errno.ENOTSUP,errno.EOPNOTSUPP): raise NotImplementedError(str(e))
            raise
    add("symlink loop is bounded",loop)

    def rename_self():
        p=w/"rename-self"; p.write_bytes(b"self"); os.rename(p,p); assert p.read_bytes()==b"self"
    add("rename path onto itself",rename_self)

    def rename_same_inode():
        a,b=w/"same-inode-a",w/"same-inode-b"; a.write_bytes(b"same"); os.link(a,b); ino=os.stat(a).st_ino
        os.rename(a,b); assert a.exists() and b.exists()
        assert os.stat(a).st_ino==ino==os.stat(b).st_ino
    add("rename two hard links to same inode is a no-op",rename_same_inode)

    def rename_empty_dir():
        a,b=w/"dir-src",w/"dir-dst"; a.mkdir(); b.mkdir(); (a/"data").write_bytes(b"tree")
        os.rename(a,b); assert not a.exists() and (b/"data").read_bytes()==b"tree"
    add("rename directory over empty directory",rename_empty_dir)

    def rename_nonempty_dir():
        a,b=w/"dir-src-nonempty",w/"dir-dst-nonempty"; a.mkdir(); b.mkdir(); (a/"a").touch(); (b/"b").touch()
        try: os.rename(a,b)
        except OSError: pass
        else: raise AssertionError("rename over nonempty directory succeeded")
        assert (a/"a").exists() and (b/"b").exists()
    add("rename over nonempty directory rejected without damage",rename_nonempty_dir)

    def stat_size():
        p=w/"stat-size"; data=os.urandom(131071); p.write_bytes(data); st=os.stat(p)
        assert st.st_size==len(data) and st.st_blocks>=0 and p.read_bytes()==data
    add("stat size agrees with readable bytes",stat_size)

    def inode_stable():
        p=w/"inode-stable"; p.write_bytes(b"before"); ino=os.stat(p).st_ino
        with open(p,"r+b") as f: f.seek(0); f.write(b"after!")
        assert os.stat(p).st_ino==ino and p.read_bytes()==b"after!"
    add("inode stable across in-place overwrite",inode_stable)

    def umask_file():
        p=w/"umask-file"; old=os.umask(0o027)
        try:
            fd=os.open(p,os.O_CREAT|os.O_EXCL|os.O_WRONLY,0o666); os.close(fd)
        finally: os.umask(old)
        assert os.stat(p).st_mode&0o777 == 0o640
    add("umask applied to created file",umask_file)

    def umask_dir():
        p=w/"umask-dir"; old=os.umask(0o027)
        try: os.mkdir(p,0o777)
        finally: os.umask(old)
        assert os.stat(p).st_mode&0o777 == 0o750
    add("umask applied to created directory",umask_dir)

    def mtime():
        p=w/"mtime"; p.write_bytes(b"a"); before=os.stat(p).st_mtime_ns; time.sleep(.03)
        with open(p,"ab") as f: f.write(b"b")
        if os.stat(p).st_mtime_ns == before:
            time.sleep(1.02)
            with open(p,"ab") as f: f.write(b"c")
        assert os.stat(p).st_mtime_ns>before
    add("mtime advances after modification",mtime)

    def fstat():
        p=w/"fstat"; p.write_bytes(os.urandom(4096)); fd=os.open(p,os.O_RDONLY)
        try:
            a,b=os.fstat(fd),os.stat(p)
            assert (a.st_ino,a.st_size,a.st_mode,a.st_nlink)==(b.st_ino,b.st_size,b.st_mode,b.st_nlink)
        finally: os.close(fd)
    add("fstat agrees with path stat",fstat)

    def statvfs():
        x=os.statvfs(w)
        assert x.f_bsize>0 and x.f_blocks>=0 and 0<=x.f_bfree<=x.f_blocks and 0<=x.f_bavail<=x.f_bfree
    add("statvfs reports sane capacity values",statvfs)

    def seek_data_hole():
        if not hasattr(os,"SEEK_DATA"): raise NotImplementedError("host lacks SEEK_DATA")
        p=w/"seek-data-hole"; fd=os.open(p,os.O_CREAT|os.O_RDWR,0o600)
        try:
            os.write(fd,b"A"*4096); os.lseek(fd,1024*1024,os.SEEK_SET); os.write(fd,b"B"*4096); os.fsync(fd)
            assert os.lseek(fd,0,os.SEEK_DATA)==0
            hole=os.lseek(fd,0,os.SEEK_HOLE); assert 0<=hole<=1024*1024
            assert os.lseek(fd,4096,os.SEEK_DATA)<=1024*1024
        except OSError as e:
            if e.errno in (errno.EINVAL,errno.ENOTSUP,errno.EOPNOTSUPP): raise NotImplementedError(str(e))
            raise
        finally: os.close(fd)
    add("SEEK_DATA and SEEK_HOLE consistency",seek_data_hole)

    def flock_conflict():
        p=w/"flock"; p.touch(); a=os.open(p,os.O_RDWR); b=os.open(p,os.O_RDWR)
        try:
            fcntl.flock(a,fcntl.LOCK_EX|fcntl.LOCK_NB)
            try: fcntl.flock(b,fcntl.LOCK_EX|fcntl.LOCK_NB)
            except OSError as e:
                if e.errno not in (errno.EAGAIN,errno.EACCES): raise
            else: raise AssertionError("second exclusive flock succeeded")
        except OSError as e:
            if e.errno in (errno.ENOSYS,errno.ENOTSUP,errno.EOPNOTSUPP): raise NotImplementedError(str(e))
            raise
        finally: os.close(a); os.close(b)
    add("flock exclusive nonblocking conflict",flock_conflict)

    def flock_release():
        p=w/"flock-exit"; p.touch()
        code='import fcntl,os,sys,time; f=os.open(sys.argv[1],os.O_RDWR); fcntl.flock(f,fcntl.LOCK_EX); print("LOCKED",flush=True); time.sleep(30)'
        child=subprocess.Popen([sys.executable,"-c",code,str(p)],stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        try:
            if child.stdout.readline().strip()!="LOCKED": raise AssertionError("child did not acquire lock")
            child.kill(); child.wait(timeout=5); fd=os.open(p,os.O_RDWR)
            try: fcntl.flock(fd,fcntl.LOCK_EX|fcntl.LOCK_NB); fcntl.flock(fd,fcntl.LOCK_UN)
            finally: os.close(fd)
        except OSError as e:
            if e.errno in (errno.ENOSYS,errno.ENOTSUP,errno.EOPNOTSUPP): raise NotImplementedError(str(e))
            raise
        finally:
            if child.poll() is None: child.kill(); child.wait()
    add("flock released after process exit",flock_release)

    def record_lock():
        p=w/"record-lock"; p.touch()
        code='import fcntl,os,struct,sys,time; f=os.open(sys.argv[1],os.O_RDWR); l=struct.pack("hhqqi",fcntl.F_WRLCK,os.SEEK_SET,0,64,0); fcntl.fcntl(f,fcntl.F_SETLK,l); print("LOCKED",flush=True); time.sleep(30)'
        child=subprocess.Popen([sys.executable,"-c",code,str(p)],stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        try:
            if child.stdout.readline().strip()!="LOCKED": raise NotImplementedError("child could not acquire record lock")
            fd=os.open(p,os.O_RDWR)
            try:
                l=struct.pack("hhqqi",fcntl.F_WRLCK,os.SEEK_SET,0,64,0)
                try: fcntl.fcntl(fd,fcntl.F_SETLK,l)
                except OSError as e:
                    if e.errno not in (errno.EACCES,errno.EAGAIN): raise
                else: raise AssertionError("conflicting process record lock succeeded")
            finally: os.close(fd)
        except OSError as e:
            if e.errno in (errno.ENOSYS,errno.EINVAL,errno.ENOTSUP,errno.EOPNOTSUPP): raise NotImplementedError(str(e))
            raise
        finally: child.kill(); child.wait()
    add("fcntl record lock excludes another process",record_lock)

    def cross_process():
        p=w/"cross-process"; data=os.urandom(65537); p.write_bytes(data)
        code='import hashlib,pathlib,sys; print(hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest())'
        got=subprocess.run([sys.executable,"-c",code,str(p)],check=True,capture_output=True,text=True).stdout.strip()
        assert got==hashlib.sha256(data).hexdigest()
    add("cross-process data visibility",cross_process)

    def readdir_recreate():
        d=w/"entry-reuse"; d.mkdir(); paths=[d/f"n{i}" for i in range(200)]
        for p in paths: p.write_bytes(p.name.encode())
        for p in paths[::2]: p.unlink()
        for i,p in enumerate(paths[::2]): p.write_bytes(f"new-{i}".encode())
        assert set(os.listdir(d))=={p.name for p in paths}
        for i,p in enumerate(paths[::2]): assert p.read_bytes()==f"new-{i}".encode()
    add("directory entries after delete and recreate",readdir_recreate)

    print(f"Mount: {root}\nScratch: {w}\n")
    try:
        for n,fn in tests: run(n,fn)
    finally:
        try: shutil.rmtree(w)
        except Exception as e: report("FAIL","scratch cleanup",str(e))
    print("="*68); print(f"RESULT: {P} passed | {F} failed | {S} skipped"); print("="*68)
    return 1 if F else 0

if __name__=="__main__": sys.exit(main())

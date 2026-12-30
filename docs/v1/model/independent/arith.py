# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) 2026 Vishal Bagade

import math
def chk(n,a,b): print(('ok   ' if a==b else 'DIFF ')+n,a,b)
def tab(name,rows,start=0,ends={}):
    p=start
    for o,s in rows:
        if o!=p: print('DIFF',name,'offset',o,'expected',p)
        p=o+s
    print('ok  ',name,'ends at',p)
tab('label',[(0,8),(8,2),(10,2),(12,2),(14,1),(15,1),(16,16),(32,16),(48,2),(50,1),(51,1),(52,1),(53,3),(56,8),(64,8),(72,8),(80,16),(96,4),(100,28)])
tab('slot',[(0,8),(8,2),(10,2),(12,4),(16,16),(32,8),(40,8),(48,32),(80,32),(112,32),(144,24),(168,24),(192,24),(216,24),(240,8),(248,8),(256,8),(264,8),(272,4),(276,4),(280,8),(288,8),(296,8),(304,16),(320,8),(328,8),(336,48),(384,8),(392,1),(393,1),(394,118)])
tab('ptr',[(0,8),(8,8),(16,4),(20,1),(21,1),(22,2),(24,16)])
tab('node',[(0,4),(4,4),(8,16),(24,8),(32,8),(40,8),(48,1),(49,1),(50,1),(51,1),(52,2),(54,2),(56,17),(73,17),(90,6)])
tab('subvol',[(0,40),(40,16),(56,8),(64,8),(72,8),(80,4),(84,4),(88,8),(96,8),(104,2),(106,1),(107,5),(112,16),(128,8),(136,24),(160,8),(168,8)])
tab('extent',[(0,8),(8,8),(16,4),(20,4),(24,1),(25,1),(26,1),(27,5),(32,8),(40,8),(48,8)])
tab('group',[(0,8),(8,8),(16,1),(17,1),(18,1),(19,5),(24,32),(56,8)])
tab('inode',[(0,8),(8,8),(16,8),(24,8),(32,4),(36,4),(40,4),(44,4),(48,8),(56,8),(64,12),(76,12),(88,12),(100,12),(112,8),(120,8),(128,8),(136,4),(140,20)])
tab('fei',[(0,1),(1,1),(2,2),(4,4),(8,8),(16,8),(24,8),(32,8),(40,8)])
tab('member',[(0,16),(16,2),(18,1),(19,1),(20,4),(24,8),(32,8),(40,8),(48,8),(56,8),(64,8),(72,8),(80,8),(88,8)])
chk('enc header 68+2+2+17+17+14',68+52,120)
chk('children plain',4000//41,97); chk('children enc',(4096-120)//57,69)
chk('group items/leaf',4000//85,47); chk('extent items/leaf',4000//77,51)
chk('extent join items',3000//77,38); chk('join children',3000//41,73)
chk('fei/leaf',4000//69,57); chk('runs/leaf claim',4000//16,250)
chk('cursor',8+8+1+1+2+4,24); chk('GONE',16+8+48,72)
J=lambda h:h+(h-1)*(h-2)
chk('J',[J(h) for h in range(2,7)],[2,5,10,17,26])
for k in (b'nxfs-commit-id-1',b'nxfs-session-id1',b'nxfs-subvol-id1a',b'nxfs-subvol-id1b',b'nxfs-device-gone'): chk(k.decode(),len(k),16)
print('16 members',8+32+16*96,'8 sys chunks',8+8+8*(8+8+2+6+math.ceil((8+3*10)/8)*8),'name',8+128,'left',3580-1576-528-136)
print('40 features, name 24 bytes:',8+40*40,' name 8:',8+40*24, 'name 16:',8+40*32)
# min items for height
def need(h):
    # alternating 1/73 children, two root children; two leaves together 39
    c=39 # two neighbours of leaves
    n=39
    for _ in range(h-2): n=n//1
    return n
chk('csum item max',32+4*256,1056); print('windows for 4096 blocks unaligned',4096//256+1,' tag windows',4096//64+1)
print('SALVAGE',88,'years',(2**48-1)/1000/86400/365.25)
print('one xattr entry max inline',1+1+255+1+4+1024,'ext',1+1+255+1+4+9+32*16)
print('data region 4096:',4096-17-64)

# -*- coding: utf-8 -*-
"""sprite.COV_CACHE 有界性回归（v2.19.3）。

覆盖率缓存原本是裸 dict：不同 DPI / 自定义皮肤尺寸会引入新 key，
每个 key 存一张 w*h 浮点列表，长会话无上限增长。本测试锁住：
  1) 上限生效，写入超限自动淘汰最久未用的键；
  2) .get() 刷新 LRU 顺序；
  3) 现有调用方（.get + [key] = value）语义不变。
"""
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, os.path.join(ROOT, 'src'))

import sprite


def check(cond, msg):
    if not cond:
        raise AssertionError(msg)
    print('  OK -', msg)


def main():
    print('[1] 默认上限存在且合理')
    check(sprite.COV_CACHE_MAX == 256,
          'COV_CACHE_MAX = 256：%r' % sprite.COV_CACHE_MAX)
    check(hasattr(sprite.COV_CACHE, 'maxsize'), 'COV_CACHE 暴露 maxsize')

    print('[2] 写满不超限，淘汰最久未用')
    c = sprite._BoundedCovCache(maxsize=3)
    c['a'] = [1]
    c['b'] = [2]
    c['c'] = [3]
    check(list(c.keys()) == ['a', 'b', 'c'], '三个键按写入顺序在列')
    _ = c.get('a')          # a 变成最近使用
    c['d'] = [4]            # 触发淘汰，应淘汰 b
    check(len(c) == 3, '写入第 4 个键后长度仍为 3')
    check('b' not in c and 'a' in c and 'c' in c and 'd' in c,
          '淘汰的是最久未用的 b：%r' % list(c.keys()))

    print('[3] 更新已有键也刷新顺序')
    c = sprite._BoundedCovCache(maxsize=3)
    c['a'] = [1]
    c['b'] = [2]
    c['c'] = [3]
    c['a'] = [1]            # 写命中，a 变成最近使用
    c['d'] = [4]
    check('b' not in c, '写命中后 a 未被淘汰，b 被淘汰：%r' % list(c.keys()))

    print('[3b] pop / popitem 等 dict API 仍可用（不覆盖 __getitem__）')
    check(c.pop('c') == [3], 'pop() 正常')
    check(c.popitem() is not None, 'popitem() 正常')

    print('[4] 更新已有键不触发淘汰')
    c = sprite._BoundedCovCache(maxsize=2)
    c['a'] = [1]
    c['b'] = [2]
    c['a'] = [9]
    check(len(c) == 2 and c['a'] == [9], '覆盖已有键不增长度、值更新')

    print('[5] cov_cached 语义不变')
    key = ('__test__', 9)
    sprite.COV_CACHE.pop(key, None)
    cov1 = sprite.cov_cached(key, 2, 2, [(1, 1, 1, 1)])
    cov2 = sprite.cov_cached(key, 2, 2, [(1, 1, 1, 1)])
    check(cov1 is cov2, '同 key 两次调用返回同一对象（命中缓存）')
    check(len(cov1) == 4, '覆盖率列表长度 = w*h')
    sprite.COV_CACHE.pop(key, None)

    print('ALL OK')


if __name__ == '__main__':
    main()

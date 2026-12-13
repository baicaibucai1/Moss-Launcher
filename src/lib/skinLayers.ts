import type { SkinViewer } from "skinview3d";
import { BufferGeometry, Float32BufferAttribute, Mesh, MeshStandardMaterial, Vector3 } from "three";

function buildLayer(base: Mesh, overlay: Mesh, texture: ImageData, thickness: number) {
  const positions: number[] = [];
  const coordinates: number[] = [];
  const indices: number[] = [];
  const colors: number[] = [];
  const { position } = base.geometry.attributes;
  const { uv } = overlay.geometry.attributes;

  for (const face of overlay.geometry.groups) {
    const first = overlay.geometry.index!.getX(face.start);
    const corner = (offset: number) => new Vector3().fromBufferAttribute(position, first + offset).multiply(base.scale);
    const origin = corner(0);
    const across = corner(1).sub(origin);
    const down = corner(2).sub(origin);
    const width = Math.round(across.length());
    const height = Math.round(down.length());
    across.normalize();
    down.normalize();

    const sample = (column: number, row: number) => {
      const horizontal = (column + .5) / width;
      const vertical = (row + .5) / height;
      const textureX = uv.getX(first) + horizontal * (uv.getX(first + 1) - uv.getX(first));
      const textureY = uv.getY(first) + vertical * (uv.getY(first + 2) - uv.getY(first));
      const pixelX = Math.floor(textureX * texture.width);
      const pixelY = Math.floor((1 - textureY) * texture.height);
      return { textureX, textureY, alpha: texture.data[4 * (pixelY * texture.width + pixelX) + 3] };
    };
    const point = (column: number, row: number) => origin.clone()
      .addScaledVector(across, column).addScaledVector(down, row);
    const expansion = new Vector3(
      1 + thickness / Math.abs(origin.x),
      1 + thickness / Math.abs(origin.y),
      1 + thickness / Math.abs(origin.z),
    );
    const neighbors = [[-1, 0], [0, 1], [1, 0], [0, -1]];
    for (let row = 0; row < height; row++) {
      for (let column = 0; column < width; column++) {
        const { textureX, textureY, alpha } = sample(column, row);
        if (!alpha) continue;
        const quad = (points: Vector3[], brightness: number) => {
          const start = positions.length / 3;
          for (const vertex of points) {
            positions.push(vertex.x, vertex.y, vertex.z);
            coordinates.push(textureX, textureY);
            colors.push(brightness, brightness, brightness);
          }
          indices.push(start, start + 1, start + 2, start, start + 2, start + 3);
        };
        const inner = [point(column, row), point(column, row + 1), point(column + 1, row + 1), point(column + 1, row)];
        const outer = inner.map((vertex) => vertex.clone().multiply(expansion));
        quad(outer, 1);
        neighbors.forEach(([deltaX, deltaY], edge) => {
          const adjacentX = column + deltaX;
          const adjacentY = row + deltaY;
          if (adjacentX >= 0 && adjacentX < width && adjacentY >= 0 && adjacentY < height &&
            sample(adjacentX, adjacentY).alpha >= alpha) return;
          const next = (edge + 1) % 4;
          quad([inner[edge], inner[next], outer[next], outer[edge]], .78);
        });
      }
    }
  }
  if (!positions.length) return null;
  const geometry = new BufferGeometry();
  geometry.setAttribute("position", new Float32BufferAttribute(positions, 3));
  geometry.setAttribute("uv", new Float32BufferAttribute(coordinates, 2));
  geometry.setAttribute("color", new Float32BufferAttribute(colors, 3));
  geometry.setIndex(indices);
  geometry.computeVertexNormals();
  return geometry;
}

export function attachSkinLayers(view: SkinViewer) {
  const player = view.playerObject.skin;
  const canvas = view.skinCanvas;
  const pixels = canvas.getContext("2d")!.getImageData(0, 0, canvas.width, canvas.height);
  const material = new MeshStandardMaterial({ map: player.map, vertexColors: true, transparent: true, alphaTest: .001 });
  const layers: { original: Mesh; solid: Mesh }[] = [];
  for (const part of [player.head, player.body, player.leftArm, player.rightArm, player.leftLeg, player.rightLeg]) {
    const base = part.innerLayer as Mesh;
    const original = part.outerLayer as Mesh;
    const geometry = buildLayer(base, original, pixels, part === player.head ? .65 : .4);
    if (!geometry) continue;
    const solid = new Mesh(geometry, material);
    solid.position.copy(base.position);
    base.parent!.add(solid);
    layers.push({ original, solid });
  }
  return {
    available: layers.length > 0,
    show(enabled: boolean) {
      for (const { original, solid } of layers) {
        original.visible = !enabled;
        solid.visible = enabled;
      }
      view.render();
    },
    dispose() {
      for (const { original, solid } of layers) {
        original.visible = true;
        solid.removeFromParent();
        solid.geometry.dispose();
      }
      material.dispose();
    },
  };
}
